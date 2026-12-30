use super::*;
use frank_agent::hooks::{AfterVerdict, HookVerdict};
use frank_types::ToolCall;
use frank_ext_wire::ext::HOOK;
use frank_panel_wire::HookRun;
use frank_types::hook::{
    HookOutcome, HookRequest, PermissionRequestInput, PostToolUseInput, PreToolUseInput,
    SessionBeforeTreeInput, TreeAnswer, UserBashInput, UserBashResult,
};

/// Calls a hook of one extension for one session and applies the wire verdicts.
#[derive(Clone)]
pub struct RemoteHooks {
    pub ext: Arc<Extension>,
    pub session_id: Arc<str>,
    pub timeout: Duration,
    pub(super) warnings: Warnings,
}

impl RemoteHooks {
    pub(super) fn declares(&self, event: HookEvent) -> bool {
        self.ext.caps.hooks.contains(&event)
    }

    /// `take` removes from the raw answer what `HookOutput` does not carry, before it is decoded.
    async fn ask<T>(
        &self,
        input: HookInput,
        cancel: &CancellationToken,
        take: impl FnOnce(&mut Value) -> T,
    ) -> Result<(HookOutput, T), CallFailure> {
        let is_user_bash = matches!(input, HookInput::UserBash(_));
        let request = HookRequest {
            session_id: self.session_id.to_string(),
            input,
        };
        let params = serde_json::to_value(request)
            .map_err(|error| CallFailure::Failed(error.to_string()))?;
        let policy = CallPolicy {
            timeout: Some(self.timeout),
            wait_after_cancel: None,
        };
        let mut answer = self
            .ext
            .client
            .request_with(HOOK, params, policy, cancel)
            .await?;
        // The limit covers the decision, not the command; cancel still stops it.
        if is_user_bash && answer["type"] == "bashPending" {
            let params = serde_json::json!({
                "sessionId": &*self.session_id,
                "runOperations": answer["token"],
            });
            let policy = CallPolicy {
                timeout: None,
                wait_after_cancel: None,
            };
            answer = self
                .ext
                .client
                .request_with(HOOK, params, policy, cancel)
                .await?;
        }
        let taken = take(&mut answer);
        let output = serde_json::from_value(answer).map_err(|error| {
            CallFailure::Failed(format!("answered an invalid hook output: {error}"))
        })?;
        Ok((output, taken))
    }

    /// One `PermissionRequest` on the wire, for a call the gate is holding. The caller asked for
    /// the call as it stands, so `Pass` allows it with the args the model sent. A miss is the human's
    /// to answer, as the other rows' `on_timeout` and `on_error` leave their event.
    pub(super) async fn permission(&self, tool_name: &str, args: &Value) -> PermissionEffect {
        if !self.declares(HookEvent::PermissionRequest) {
            return PermissionEffect::Ask;
        }
        let tool_call = ToolCall {
            id: String::new(),
            name: tool_name.to_owned(),
            arguments: args.as_object().cloned().unwrap_or_default(),
            arguments_error: None,
            thought_signature: None,
        };
        let input = HookInput::PermissionRequest(PermissionRequestInput { tool_call });
        let answer = self.ask(input, &CancellationToken::new(), |_| ()).await;
        match answer.map(|(output, ())| output) {
            Ok(HookOutput::Pass {}) => PermissionEffect::Allow { args: args.clone() },
            Ok(HookOutput::Block { reason }) => PermissionEffect::Deny { message: reason },
            Ok(other) => {
                self.note(
                    HookEvent::PermissionRequest.wire(),
                    Miss::Failure(format!(
                        "answered {}, which PermissionRequest does not allow",
                        other.kind().name()
                    )),
                );
                PermissionEffect::Ask
            }
            Err(failure) => {
                self.note(HookEvent::PermissionRequest.wire(), failure.into());
                PermissionEffect::Ask
            }
        }
    }

    /// Asks the hook for `event` and records the run for the panel: its outcome, how long it took
    /// and, for a refusal, the reason.
    pub(super) async fn run_hook(
        &self,
        event: HookEvent,
        input: HookInput,
        cancel: &CancellationToken,
    ) -> Result<HookOutput, CallFailure> {
        self.run_hook_taking(event, input, cancel, |_| ())
            .await
            .map(|(output, ())| output)
    }

    /// `run_hook` for an event whose answer carries more than a `HookOutput`: see `ask`.
    async fn run_hook_taking<T>(
        &self,
        event: HookEvent,
        input: HookInput,
        cancel: &CancellationToken,
        take: impl FnOnce(&mut Value) -> T,
    ) -> Result<(HookOutput, T), CallFailure> {
        let started = std::time::Instant::now();
        let answer = self.ask(input, cancel, take).await;
        let elapsed_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        let (outcome, reason) = match &answer {
            Ok((output, _)) => event.judge(output),
            Err(CallFailure::TimedOut(limit)) => {
                let refused =
                    event == HookEvent::PreToolUse && self.ext.row.on_timeout == OnFailure::Block;
                (
                    if refused {
                        HookOutcome::Refused
                    } else {
                        HookOutcome::TimedOut
                    },
                    refused.then(|| format!("timed out after {}ms", limit.as_millis())),
                )
            }
            // The run was cancelled, so the call never answered: it is not a failure to tally.
            Err(CallFailure::Cancelled { .. }) => return answer,
            Err(CallFailure::Failed(why)) => {
                let refused =
                    event == HookEvent::PreToolUse && self.ext.row.on_error == OnFailure::Block;
                (
                    if refused {
                        HookOutcome::Refused
                    } else {
                        HookOutcome::Failed
                    },
                    refused.then(|| why.clone()),
                )
            }
        };
        let timed_out = matches!(answer, Err(CallFailure::TimedOut(_)));
        crate::hooks::Tally::shared().record(
            crate::hooks::Key::new(&self.ext.name, event),
            HookRun {
                outcome,
                reason,
                elapsed_ms,
                at_ms: frank_types::now_ms(),
            },
            timed_out,
        );
        answer
    }

    /// Maps one request hook's answer to its verdict. A miss passes the request through, as
    /// `prompt_submit` does for its event.
    pub(super) fn request_verdict(
        &self,
        event: HookEvent,
        answer: Result<HookOutput, CallFailure>,
    ) -> RequestVerdict {
        match answer {
            Ok(HookOutput::Pass {}) => RequestVerdict::Pass,
            Ok(HookOutput::Messages { messages }) => RequestVerdict::Messages(messages),
            Ok(HookOutput::System {
                system_prompt,
                messages,
            }) if event == HookEvent::ContextWithSystem => RequestVerdict::System {
                system_prompt,
                messages,
            },
            Ok(other) => {
                self.note(
                    event.wire(),
                    Miss::Failure(format!(
                        "answered {}, which {} does not allow",
                        other.kind().name(),
                        event.wire()
                    )),
                );
                RequestVerdict::Pass
            }
            // A cancelled run stops waiting on the hook; that is not an extension failure.
            Err(CallFailure::Cancelled { .. }) => RequestVerdict::Pass,
            Err(failure) => {
                self.note(event.wire(), failure.into());
                RequestVerdict::Pass
            }
        }
    }

    /// Records a hook miss on an event whose miss passes the call through.
    pub(super) fn note(&self, event: &str, miss: Miss) {
        let row = &self.ext.name;
        let text = match miss {
            Miss::Timeout(ms) => format!("extension {row} hook {event} timed out after {ms}ms"),
            Miss::Failure(why) => format!("extension {row} hook {event} failed: {why}"),
        };
        warn(&self.warnings, text);
    }

    /// The verdict of a PreToolUse miss, under the row's `onTimeout` or `onError`.
    fn pre_tool_miss(&self, miss: Miss) -> HookVerdict {
        let row = &self.ext.name;
        let (text, policy) = match &miss {
            Miss::Timeout(ms) => (
                format!("Extension {row} timed out after {ms}ms"),
                &self.ext.row.on_timeout,
            ),
            Miss::Failure(why) => (
                format!("Extension {row} failed: {why}"),
                &self.ext.row.on_error,
            ),
        };
        self.note(HookEvent::PreToolUse.wire(), miss);
        match policy {
            OnFailure::Block => HookVerdict::Block(text.into()),
            OnFailure::Pass => {
                warn(&self.warnings, text);
                HookVerdict::Pass
            }
        }
    }
}

impl CallHooks for RemoteHooks {
    fn before<'a>(
        &'a self,
        call: &'a ToolCall,
        parent: Option<&'a str>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, HookVerdict> {
        Box::pin(async move {
            if !self.declares(HookEvent::PreToolUse) {
                return HookVerdict::Pass;
            }
            let input = HookInput::PreToolUse(PreToolUseInput {
                tool_call: call.clone(),
                parent_tool_call_id: parent.map(str::to_owned),
            });
            match self.run_hook(HookEvent::PreToolUse, input, cancel).await {
                Ok(HookOutput::Pass {}) => HookVerdict::Pass,
                Ok(HookOutput::Rewrite { arguments }) => HookVerdict::Rewrite(arguments),
                Ok(HookOutput::Block { reason }) => {
                    let reason = if reason.is_empty() {
                        "Tool execution was blocked".to_owned()
                    } else {
                        reason
                    };
                    HookVerdict::Block(reason.into())
                }
                Ok(HookOutput::Context { additional_context })
                    if additional_context.trim().is_empty() =>
                {
                    HookVerdict::Pass
                }
                Ok(HookOutput::Context { additional_context }) => {
                    HookVerdict::Context(additional_context.into())
                }
                Ok(other) => self.pre_tool_miss(Miss::Failure(format!(
                    "answered {}, which PreToolUse does not allow",
                    other.kind().name()
                ))),
                Err(_) if cancel.is_cancelled() => HookVerdict::Pass,
                Err(failure) => self.pre_tool_miss(failure.into()),
            }
        })
    }

    fn after<'a>(
        &'a self,
        call: &'a ToolCall,
        parent: Option<&'a str>,
        result: &'a AgentToolResult,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, AfterVerdict> {
        Box::pin(async move {
            if !self.declares(HookEvent::PostToolUse) {
                return AfterVerdict::Pass;
            }
            let input = HookInput::PostToolUse(PostToolUseInput {
                tool_call: call.clone(),
                content: result.content.clone(),
                details: result.details.clone(),
                is_error: result.is_error,
                parent_tool_call_id: parent.map(str::to_owned),
            });
            match self.run_hook(HookEvent::PostToolUse, input, cancel).await {
                Ok(HookOutput::Pass {}) => AfterVerdict::Pass,
                Ok(HookOutput::Edit(edit)) => AfterVerdict::Edit(edit),
                Ok(other) => {
                    self.note(
                        HookEvent::PostToolUse.wire(),
                        Miss::Failure(format!(
                            "answered {}, which PostToolUse does not allow",
                            other.kind().name()
                        )),
                    );
                    AfterVerdict::Pass
                }
                Err(_) if cancel.is_cancelled() => AfterVerdict::Pass,
                Err(failure) => {
                    self.note(HookEvent::PostToolUse.wire(), failure.into());
                    AfterVerdict::Pass
                }
            }
        })
    }
}

/// The hook caller of one extension for `root`, with its row's timeout.
pub(super) fn remote_hooks(registry: &Registry, root: &str, ext: &Arc<Extension>) -> RemoteHooks {
    RemoteHooks {
        ext: ext.clone(),
        session_id: Arc::from(root),
        timeout: ext
            .row
            .hook_timeout_ms
            .map_or(registry.hook_timeout, Duration::from_millis),
        warnings: registry.warnings.clone(),
    }
}

/// The extension rows that answer a `PermissionRequest`, in attach order. Every declaring row
/// answers, so an early Allow cannot hide a later Deny: a Deny decides the call, otherwise an
/// Allow does with the first row's args, and a set of rows that all miss leaves it to the human.
pub(super) struct PermissionHooks(pub(super) Vec<RemoteHooks>);

impl PermissionRequestHook for PermissionHooks {
    fn request<'a>(
        &'a self,
        tool_name: &'a str,
        args: &'a Value,
    ) -> BoxFuture<'a, PermissionEffect> {
        Box::pin(async move {
            let mut allowed: Option<Value> = None;
            let mut denied: Option<String> = None;
            for hooks in &self.0 {
                match hooks.permission(tool_name, args).await {
                    PermissionEffect::Ask => {}
                    PermissionEffect::Allow { args: updated } => {
                        allowed.get_or_insert(updated);
                    }
                    PermissionEffect::Deny { message } => {
                        denied.get_or_insert(message);
                    }
                }
            }
            if let Some(message) = denied {
                return PermissionEffect::Deny { message };
            }
            match allowed {
                Some(args) => PermissionEffect::Allow { args },
                None => PermissionEffect::Ask,
            }
        })
    }
}

impl StopHooks for RemoteHooks {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        Box::pin(async move {
            if !self.declares(HookEvent::Stop) {
                return StopVerdict::Stop;
            }
            let message: Option<&AssistantMessage> =
                end.messages.iter().rev().find_map(|message| match message {
                    Message::Assistant(assistant) => Some(assistant),
                    _ => None,
                });
            let Some(message) = message else {
                return StopVerdict::Stop;
            };
            let input = HookInput::Stop(StopInput {
                stop_hook_active: end.stop_hook_active,
                message: message.clone(),
            });
            match self.run_hook(HookEvent::Stop, input, cancel).await {
                Ok(HookOutput::Pass {}) => StopVerdict::Stop,
                Ok(HookOutput::Block { reason }) => {
                    StopVerdict::Continue(vec![Message::User(UserMessage {
                        content: UserMessageContent::Text(reason),
                        timestamp: frank_types::now_ms(),
                    })])
                }
                Ok(other) => {
                    self.note(
                        HookEvent::Stop.wire(),
                        Miss::Failure(format!(
                            "answered {}, which Stop does not allow",
                            other.kind().name()
                        )),
                    );
                    StopVerdict::Stop
                }
                Err(_) if cancel.is_cancelled() => StopVerdict::Stop,
                Err(failure) => {
                    self.note(HookEvent::Stop.wire(), failure.into());
                    StopVerdict::Stop
                }
            }
        })
    }
}

impl SessionHooks for RemoteHooks {
    fn session_start<'a>(&'a self, input: &'a SessionStartInput) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if !self.declares(HookEvent::SessionStart) {
                return;
            }
            if let Err(failure) = self
                .run_hook(
                    HookEvent::SessionStart,
                    HookInput::SessionStart(input.clone()),
                    &CancellationToken::new(),
                )
                .await
            {
                self.note(HookEvent::SessionStart.wire(), failure.into());
            }
        })
    }

    fn session_end<'a>(&'a self, input: &'a SessionEndInput) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if !self.declares(HookEvent::SessionEnd) {
                return;
            }
            if let Err(failure) = self
                .run_hook(
                    HookEvent::SessionEnd,
                    HookInput::SessionEnd(input.clone()),
                    &CancellationToken::new(),
                )
                .await
            {
                self.note(HookEvent::SessionEnd.wire(), failure.into());
            }
        })
    }

    fn prompt_submit<'a>(
        &'a self,
        input: &'a UserPromptSubmitInput,
    ) -> BoxFuture<'a, PromptVerdict> {
        Box::pin(async move {
            if !self.declares(HookEvent::UserPromptSubmit) {
                return PromptVerdict::Pass;
            }
            match self
                .run_hook(
                    HookEvent::UserPromptSubmit,
                    HookInput::UserPromptSubmit(input.clone()),
                    &CancellationToken::new(),
                )
                .await
            {
                Ok(HookOutput::Pass {}) => PromptVerdict::Pass,
                Ok(HookOutput::Context { additional_context }) => {
                    PromptVerdict::Context(additional_context.into())
                }
                Ok(HookOutput::Transform { text }) => PromptVerdict::Transform(text),
                Ok(HookOutput::Block { reason }) => PromptVerdict::Block(reason.into()),
                Ok(other) => {
                    self.note(
                        HookEvent::UserPromptSubmit.wire(),
                        Miss::Failure(format!(
                            "answered {}, which UserPromptSubmit does not allow",
                            other.kind().name()
                        )),
                    );
                    PromptVerdict::Pass
                }
                Err(failure) => {
                    self.note(HookEvent::UserPromptSubmit.wire(), failure.into());
                    PromptVerdict::Pass
                }
            }
        })
    }

    fn before_tree<'a>(
        &'a self,
        input: &'a SessionBeforeTreeInput,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Option<TreeAnswer>> {
        Box::pin(async move {
            if !self.declares(HookEvent::SessionBeforeTree) {
                return None;
            }
            let input = HookInput::SessionBeforeTree(input.clone());
            let answer = self
                .run_hook_taking(HookEvent::SessionBeforeTree, input, cancel, |raw| {
                    raw.as_object_mut()
                        .and_then(|answer| answer.remove("errors"))
                })
                .await;
            let answer = answer.map(|(output, errors)| {
                for error in errors
                    .as_ref()
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(why) = error.as_str() {
                        self.note("session_before_tree", Miss::Failure(why.to_owned()));
                    }
                }
                output
            });
            match answer {
                Ok(HookOutput::Pass {}) => None,
                Ok(HookOutput::Tree(answer)) => Some(answer),
                Ok(other) => {
                    self.note(
                        HookEvent::SessionBeforeTree.wire(),
                        Miss::Failure(format!(
                            "answered {}, which SessionBeforeTree does not allow",
                            other.kind().name()
                        )),
                    );
                    None
                }
                Err(_) if cancel.is_cancelled() => None,
                Err(failure) => {
                    self.note(HookEvent::SessionBeforeTree.wire(), failure.into());
                    None
                }
            }
        })
    }

    fn user_bash<'a>(
        &'a self,
        input: &'a UserBashInput,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Option<UserBashResult>, String>> {
        Box::pin(async move {
            if !self.declares(HookEvent::UserBash) {
                return Ok(None);
            }
            let input = HookInput::UserBash(input.clone());
            let miss = match self.run_hook(HookEvent::UserBash, input, cancel).await {
                Ok(HookOutput::Pass {}) => return Ok(None),
                Ok(HookOutput::BashResult(result)) => return Ok(Some(result)),
                Ok(other) => Miss::Failure(format!(
                    "answered {}, which UserBash does not allow",
                    other.kind().name()
                )),
                Err(_) if cancel.is_cancelled() => return Ok(None),
                Err(failure) => failure.into(),
            };
            let row = &self.ext.name;
            let text = match &miss {
                Miss::Timeout(ms) => format!("Extension {row} timed out after {ms}ms"),
                Miss::Failure(why) => format!("Extension {row} failed: {why}"),
            };
            self.note(HookEvent::UserBash.wire(), miss);
            Err(text)
        })
    }
}

impl RequestHooks for RemoteHooks {
    fn context<'a>(
        &'a self,
        messages: &'a [Message],
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, RequestVerdict> {
        Box::pin(async move {
            if !self.declares(HookEvent::Context) {
                return RequestVerdict::Pass;
            }
            let input = HookInput::Context(ContextInput {
                messages: messages.to_vec(),
            });
            let answer = self.run_hook(HookEvent::Context, input, cancel).await;
            self.request_verdict(HookEvent::Context, answer)
        })
    }

    fn context_with_system<'a>(
        &'a self,
        messages: &'a [Message],
        system_prompt: &'a str,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, RequestVerdict> {
        Box::pin(async move {
            if !self.declares(HookEvent::ContextWithSystem) {
                return RequestVerdict::Pass;
            }
            let input = HookInput::ContextWithSystem(ContextWithSystemInput {
                messages: messages.to_vec(),
                system_prompt: system_prompt.to_owned(),
            });
            let answer = self
                .run_hook(HookEvent::ContextWithSystem, input, cancel)
                .await;
            self.request_verdict(HookEvent::ContextWithSystem, answer)
        })
    }
}

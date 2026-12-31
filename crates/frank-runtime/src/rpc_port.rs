//! `Chat` as stdio dispatch sees it: the [`RpcChat`] port `frank-rpc` declares. Each method calls the inherent `Chat` method by path, so the impl cannot recurse into itself, and maps the coding side's error and enum types onto the port's by variant.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Result, anyhow, bail};
use frank_rpc::port::{
    self as rpc, CompactionFailed, CycleDirection, ModelCatalog, ModelChoice, ModelCycle, Navigated, RpcChat,
    SkippedChoice, TreeError,
};
use frank_rpc::protocol::{RpcCompaction, RpcHandoff, RpcModel};
use frank_rpc::commands::stdio::freeze::Freeze;
use frank_ext_wire::ext::{CommandReply, CommandSpec};
use frank_panel_wire::ExtensionsView;
use frank_types::{AgentEvent, Call, ImageContent, Message, PromptSource, ThinkingLevel};
use serde_json::{Value, json, to_value};
use tokio_util::sync::CancellationToken;

use crate::runtime::{self, Chat};
use frank_session::session::{SessionListing, store};
use frank_archive::session_search::picker::{PreviewLine, Query, hit_line, matching_paths, tail};
use frank_settings::rpc::ROWS;

/// The record cap as the process loaded it. Set once, by [`publish_record_max_bytes`].
static RECORD_MAX_BYTES: OnceLock<usize> = OnceLock::new();

/// The chat-call deadline as the process loaded it. Set once, by [`publish_call_timeout_secs`].
static CALL_TIMEOUT_SECS: OnceLock<u64> = OnceLock::new();

/// Publishes the loaded `rpc.recordMaxBytes`. Apply::NewProcess: the first publish wins and a later
/// one is ignored, because a running process frames its wire with the cap it started with.
pub fn publish_record_max_bytes(value: usize) {
    install_wire_cap();
    let _ = RECORD_MAX_BYTES.set(value);
}

/// Points the wire crate's record-cap reader at [`record_max_bytes`]. Idempotent.
pub fn install_wire_cap() {
    frank_rpc::transport::install_record_cap(record_max_bytes);
    frank_rpc::host::install_call_deadline(call_deadline);
}

/// Publishes the loaded `rpc.callTimeoutSecs`. The first publish wins.
pub fn publish_call_timeout_secs(value: u64) {
    install_wire_cap();
    let _ = CALL_TIMEOUT_SECS.set(value);
}

/// The chat-call deadline: the published `rpc.callTimeoutSecs`, or the row default when none was
/// published. Zero is no deadline.
pub fn call_deadline() -> std::time::Duration {
    let secs = CALL_TIMEOUT_SECS.get().copied().unwrap_or_else(|| {
        let row = ROWS
            .iter()
            .find(|row| row.id == "rpc.callTimeoutSecs")
            .expect("rpc.callTimeoutSecs has a row");
        row.default
            .parse()
            .expect("the rpc.callTimeoutSecs row default is an integer")
    });
    std::time::Duration::from_secs(secs)
}

/// The daemon-wire record cap: the published `rpc.recordMaxBytes`, or the row default when none was
/// published.
pub fn record_max_bytes() -> usize {
    RECORD_MAX_BYTES.get().copied().unwrap_or_else(|| {
        let row = ROWS
            .iter()
            .find(|row| row.id == "rpc.recordMaxBytes")
            .expect("rpc.recordMaxBytes has a row");
        row.default
            .parse()
            .expect("the rpc.recordMaxBytes row default is an integer")
    })
}

fn compact_error(error: runtime::CompactError) -> rpc::CompactError {
    match error {
        runtime::CompactError::Nothing(reason) => rpc::CompactError::Nothing(reason),
        runtime::CompactError::Already => rpc::CompactError::Already,
        runtime::CompactError::Cancelled => rpc::CompactError::Cancelled,
        runtime::CompactError::Failed(text) => rpc::CompactError::Failed(text),
    }
}

fn failed(outcome: Option<runtime::CompactionFailed>) -> Option<CompactionFailed> {
    outcome.map(|failure| CompactionFailed(failure.0))
}

fn model_choice(row: runtime::ModelChoice) -> ModelChoice {
    ModelChoice {
        provider: row.provider,
        id: row.id,
        name: row.name,
        window_tokens: row.window_tokens,
        reasoning: row.reasoning,
        cost: row.cost,
        input: row.input,
        max_tokens: row.max_tokens,
        accounts: row.accounts,
    }
}

/// Runs `work` on the blocking pool and waits for its answer. The picker's listings, live-file walk,
/// index reads and whole-history reads touch the session files, which the daemon's one runtime thread
/// must not do.
pub(crate) async fn on_blocking_pool<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| anyhow!("session read failed: {error}"))?
}

fn preview_json(line: &PreviewLine) -> Value {
    json!({"role": line.role, "text": line.text})
}

/// Refuses a session file outside the sessions root. Both paths resolve first, so `..` cannot climb
/// out of the root.
fn under_sessions_root(chat: &Chat, path: &Path) -> Result<()> {
    under_root(chat.sessions_root(), path)
}

/// Fails unless `path` resolves under `root`. Both are canonicalized, which stats the path.
fn under_root(root: &Path, path: &Path) -> Result<()> {
    let root = std::fs::canonicalize(root)?;
    let file = std::fs::canonicalize(path)?;
    if !file.starts_with(&root) {
        bail!(
            "session file is outside the sessions root: {}",
            path.display()
        );
    }
    Ok(())
}

impl RpcChat for Chat {
    fn history(&self) -> Result<Vec<Message>> {
        Chat::history_once(self)
    }

    fn history_read(&self) -> impl Future<Output = Result<Vec<Message>>> + use<> {
        let cap = self.bash_run_context_bytes();
        self.read_off_loop(move |reader| {
            Ok(reader.build_session_context_handoff(Some(cap))?.messages)
        })
    }

    fn message_count(&self) -> impl Future<Output = Result<usize>> + use<> {
        // The count reads the branch and the entry heads only: no message body is built.
        self.read_off_loop(move |reader| reader.context_message_count())
    }

    fn branch_messages(&self) -> Result<Vec<Message>> {
        Chat::branch_messages(self)
    }

    fn transcript_tails(
        &self,
        views: &[rpc::TranscriptView],
        first: &mut dyn FnMut(usize, &[usize]) -> usize,
    ) -> Result<Vec<Vec<Value>>> {
        Chat::transcript_tails(self, views, first)
    }

    fn round_open_at(&self, at_ms: i64) -> Result<bool> {
        Chat::round_open_at(self, at_ms)
    }

    fn tree(&self) -> impl Future<Output = Result<Vec<Value>>> + use<> {
        self.read_off_loop(|reader| {
            reader
                .entries()?
                .iter()
                .map(|entry| Ok(to_value(entry)?))
                .collect()
        })
    }

    fn control_entries(&self) -> Result<Vec<Value>> {
        Chat::control_entries(self)?
            .iter()
            .map(|entry| Ok(to_value(entry)?))
            .collect()
    }

    fn leaf_id(&self) -> Option<String> {
        Chat::leaf_id(self)
    }

    fn leaf_seq(&self) -> Option<usize> {
        Chat::leaf_seq(self)
    }

    fn leaves_messages(&self, id: &str) -> Result<bool> {
        Chat::leaves_messages(self, id)
    }

    fn branch_message_floor_ms(&self) -> Option<i64> {
        Chat::branch_message_floor_ms(self)
    }

    fn last_call(&self) -> Result<Option<Call>> {
        Chat::last_call(self)
    }

    fn receipt(&self) -> Result<Value> {
        Ok(to_value(Chat::receipt(self))?)
    }

    fn tombstones(&self) -> Vec<Value> {
        Chat::tombstones(self, |tombstone| {
            json!({"line": tombstone.line, "reason": tombstone.reason})
        })
    }

    fn fork_at(&self, seq: usize) -> Result<Value> {
        let fork = Chat::fork_at(self, seq)?;
        Ok(json!({"path": fork.path, "seq": fork.seq, "parentId": fork.parent_id}))
    }

    fn rewind(&self, turns: usize) -> Result<Value> {
        let outcome = Chat::rewind(self, turns)?;
        Ok(json!({"keptSeqs": outcome.kept_seqs, "removedSeqs": outcome.removed_seqs}))
    }

    async fn undo(&self, redo: bool) -> Result<Value> {
        let undone = Chat::undo(self, redo).await?;
        Ok(json!({"redone": undone.redone, "lines": undone.lines}))
    }

    async fn navigate(&self, id: &str) -> Result<Navigated> {
        let moved = Chat::navigate(self, id).await?;
        Ok(Navigated {
            editor_text: moved.editor_text,
        })
    }

    async fn navigate_summarized(
        &self,
        id: &str,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Navigated, TreeError> {
        match Chat::navigate_summarized(self, id, instructions, cancel).await {
            Ok(moved) => Ok(Navigated {
                editor_text: moved.editor_text,
            }),
            Err(runtime::TreeError::Cancelled) => Err(TreeError::Cancelled),
            Err(runtime::TreeError::Failed(text)) => Err(TreeError::Failed(text)),
        }
    }

    async fn compact(
        &self,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<RpcCompaction, rpc::CompactError> {
        let outcome = Chat::compact(self, instructions, cancel)
            .await
            .map_err(compact_error)?;
        Ok(RpcCompaction {
            summary: outcome.summary,
            first_kept_entry_id: outcome.first_kept_entry_id,
            tokens_before: outcome.tokens_before,
            estimated_tokens_after: outcome.tokens_after,
        })
    }

    async fn handoff(
        &self,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<RpcHandoff, rpc::CompactError> {
        let outcome = Chat::handoff(self, instructions, cancel)
            .await
            .map_err(compact_error)?;
        Ok(RpcHandoff {
            note_path: outcome.note_path.display().to_string(),
            note_tokens: outcome.note_tokens,
            tokens_before: outcome.tokens_before,
        })
    }

    async fn run_bash(
        &self,
        command: &str,
        exclude_from_context: bool,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let run = Chat::run_bash(self, command, exclude_from_context, &mut |_| {}, cancel).await?;
        Ok(to_value(run)?)
    }

    async fn btw(&self, question: &str, cancel: &CancellationToken) -> Result<String> {
        Chat::btw(self, question, cancel).await
    }

    async fn share_page(&self) -> Result<Value> {
        let config = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?.share;
        let page = Chat::session_html(self).await?;
        Ok(to_value(frank_session::share::share_html(&page, &config).await?)?)
    }

    fn hook_rows(&self) -> Result<Value> {
        Ok(to_value(frank_extensions::hooks::Tally::shared().rows())?)
    }

    fn model_row(&self) -> RpcModel {
        let row = Chat::model_row(self);
        RpcModel {
            id: row.model.id,
            name: row.model.name,
            provider: row.model.provider,
            reasoning: row.model.reasoning,
            context_window: row.model.context_window,
            max_tokens: row.model.max_tokens,
        }
    }

    fn model_id(&self) -> String {
        Chat::model_id(self)
    }

    fn provider(&self) -> String {
        Chat::provider(self)
    }

    fn thinking(&self) -> (bool, ThinkingLevel) {
        Chat::thinking(self)
    }

    fn available_thinking_levels(&self) -> Vec<ThinkingLevel> {
        Chat::available_thinking_levels(self)
    }

    fn steering_mode(&self) -> &'static str {
        Chat::steering_mode(self)
    }

    fn follow_up_mode(&self) -> &'static str {
        Chat::follow_up_mode(self)
    }

    fn is_compacting(&self) -> bool {
        Chat::is_compacting(self)
    }

    fn turn_running(&self) -> bool {
        Chat::turn_running(self)
    }

    fn auto_compaction_enabled(&self) -> bool {
        Chat::auto_compaction_enabled(self)
    }

    fn session_file(&self) -> Option<PathBuf> {
        Chat::session_file(self)
    }

    fn session_id(&self) -> Option<String> {
        Chat::session_id(self)
    }

    fn session_name(&self) -> Option<String> {
        Chat::session_name(self)
    }

    fn parent_session(&self) -> Option<String> {
        Chat::session_header(self).parent_session
    }

    fn approval_session(&self) -> String {
        Chat::approval_session(self)
    }

    fn session_dir(&self) -> &Path {
        Chat::session_dir(self)
    }

    async fn sessions(&self, all_projects: bool) -> Result<Vec<Value>> {
        let root = self.sessions_root().to_path_buf();
        let dir = Chat::session_dir(self).to_path_buf();
        on_blocking_pool(move || {
            Ok(SessionListing::in_project_dirs(&root, &dir, all_projects)
                .into_iter()
                .map(|session| {
                    json!({
                        "path": session.path,
                        "id": session.id,
                        "name": session.name,
                        "firstMessage": crate::own_text(&session.first_message),
                        "messageCount": session.message_count,
                        "activityMs": session.activity_ms,
                        "createdMs": session.created_ms,
                        "project": session.project,
                        "kind": session.kind.name(),
                    })
                })
                .collect())
        })
        .await
    }

    fn pending_message_count(&self) -> usize {
        Chat::pending_message_count(self)
    }

    fn mirror_max_bytes(&self) -> usize {
        Chat::mirror_max_bytes(self)
    }

    fn chain(&self) -> Option<String> {
        Chat::chain(self)
    }

    fn context_window(&self) -> Option<u64> {
        Chat::context_window(self)
    }

    fn plan_on(&self) -> bool {
        Chat::plan_on(self)
    }

    fn advisor_on(&self) -> bool {
        Chat::advisor_on(self)
    }

    fn reload_pending(&self) -> bool { Chat::reload_pending(self) }
    async fn apply_plan_toggle(&self) -> Result<()> { Chat::apply_plan_toggle(self).await }
    fn vibe_on(&self) -> bool {
        Chat::vibe_on(self)
    }

    fn fast_on(&self) -> bool {
        Chat::fast_on(self)
    }

    async fn set_fast(&self, on: bool) -> Result<()> {
        Chat::set_fast(self, on)
    }

    fn subagents_on(&self) -> bool {
        Chat::subagents_on(self)
    }

    fn goal_settings(&self) -> Value {
        let goal = Chat::goal_settings(self);
        json!({
            "maxRounds": goal.max_rounds, "maxTurns": goal.max_turns_per_round,
            "maxTokens": goal.max_tokens,
            "maxIdleRounds": goal.max_idle_rounds,
            "doneCheck": goal.done_check,
            "doneCheckTimeoutSecs": goal.done_check_timeout_secs,
            "backgroundWaitSecs": goal.background_wait_secs,
        })
    }

    fn goal_prompt(&self) -> Result<String> {
        Chat::goal_prompt(self)
    }

    fn record_goal_value(&self, record: &Value) -> Result<Value> {
        let record: crate::goal::GoalRecord = serde_json::from_value(record.clone())?;
        Chat::record_goal(self, &record)?;
        Ok(json!({"goal": to_value(Chat::goal(self))?}))
    }

    fn profile_report(&self) -> Result<Value> {
        Ok(to_value(Chat::profile_report(self))?)
    }

    fn job_summaries(&self) -> Vec<Value> {
        Chat::job_summaries(self)
            .into_iter()
            .map(|job| {
                json!({
                    "id": job.id,
                    "command": job.command,
                    "kind": job.kind.word(),
                    "mode": job.mode.map(|mode| mode.as_str()),
                    "running": job.running,
                    "exitCode": job.exit_code,
                    "timedOut": job.timed_out,
                    "cancelled": job.cancelled,
                    "outputPath": job.output_path,
                    "wallSecs": job.wall_secs,
                })
            })
            .collect()
    }

    fn running_jobs(&self) -> usize {
        Chat::running_jobs(self)
    }

    fn running_work(&self) -> usize {
        self.goal_work_running()
    }

    fn template_rows(&self) -> Vec<Value> {
        let templates = Chat::templates(self);
        templates
            .iter()
            .map(|template| {
                json!({"name": template.name, "description": template.description, "argumentHint": template.argument_hint, "source": "prompt"})
            })
            .collect()
    }

    fn skill_rows(&self) -> Vec<Value> {
        let skills = Chat::skills(self);
        skills
            .iter()
            .map(|skill| json!({"name": skill.name, "description": skill.description}))
            .collect()
    }

    fn command_rows(&self, builtin: &[String]) -> Vec<Value> {
        let templates = Chat::templates(self);
        let skills = Chat::skills(self);
        let extension_specs = if builtin.is_empty() {
            Chat::extension_command_specs(self)
        } else {
            let names: Vec<&str> = builtin.iter().map(String::as_str).collect();
            Chat::extension_commands(self, &names)
        };
        let extensions = extension_specs.into_iter().map(|command| {
            json!({"name": command.name, "description": command.description, "source": "extension"})
        });
        let prompts = templates.iter().map(|template| {
            json!({"name": template.name, "description": template.description, "source": "prompt",
                "sourceInfo": {"path": template.file_path}})
        });
        let skill_rows = skills.iter().map(|skill| {
            json!({"name": format!("skill:{}", skill.name), "description": skill.description, "source": "skill",
                "sourceInfo": {"path": skill.file_path, "baseDir": skill.base_dir}})
        });
        extensions.chain(prompts).chain(skill_rows).collect()
    }

    fn extension_commands(&self, builtin: &[&str]) -> Vec<CommandSpec> {
        Chat::extension_commands(self, builtin)
    }

    fn extensions_view(&self) -> Option<ExtensionsView> {
        Chat::extensions_view(self)
    }

    fn magic_words(&self) -> Vec<String> {
        Chat::magic_words(self)
    }

    fn model_roles(&self) -> BTreeMap<String, String> {
        Chat::model_roles(self)
    }

    fn seat_roles(&self) -> Vec<String> {
        Chat::seat_roles(self)
    }

    fn default_model(&self) -> Option<(&str, &str)> {
        Chat::default_model(self)
    }

    fn catalog_models(&self) -> Result<ModelCatalog> {
        let (rows, skipped) = Chat::catalog_models(self)?;
        Ok(ModelCatalog {
            rows: rows.into_iter().map(model_choice).collect(),
            skipped: skipped
                .into_iter()
                .map(|row| SkippedChoice {
                    path: row.path,
                    index: row.index,
                    provider: row.provider,
                    id: row.id,
                    reason: row.reason,
                })
                .collect(),
        })
    }

    fn available_models(&self) -> Result<Vec<ModelChoice>> {
        Ok(Chat::available_models(self)?
            .into_iter()
            .map(model_choice)
            .collect())
    }

    fn thinking_cache_notes(&self) -> Result<BTreeMap<String, String>> {
        Chat::thinking_cache_notes(self)
    }

    fn unknown_command(&self, text: &str) -> Option<String> {
        Chat::unknown_command(self, text)
    }

    fn take_warnings(&self) -> Vec<String> {
        // The RPC dispatcher prints these with `eprintln!`, not `emit_warning`, so filter here.
        let mut warnings = Chat::take_warnings(self);
        warnings.retain(|line| runtime::setup::first_report(line));
        warnings
    }

    fn set_advisor(&self, on: bool) {
        Chat::set_advisor(self, on);
    }

    fn set_auto_compaction_enabled(&mut self, enabled: bool) {
        Chat::set_auto_compaction_enabled(self, enabled);
    }

    fn set_auto_retry_enabled(&mut self, enabled: bool) {
        Chat::set_auto_retry_enabled(self, enabled);
    }

    fn set_thinking_level(&self, level: ThinkingLevel) -> Result<(ThinkingLevel, Option<String>)> {
        Chat::set_thinking_level(self, level)
    }

    async fn set_model(&self, selector: &str) -> Result<Option<String>> {
        Chat::set_model(self, selector).await
    }

    async fn cycle_model(&self, direction: CycleDirection) -> Result<ModelCycle> {
        let direction = match direction {
            CycleDirection::Forward => runtime::CycleDirection::Forward,
            CycleDirection::Backward => runtime::CycleDirection::Backward,
        };
        Ok(match Chat::cycle_model(self, direction).await? {
            runtime::ModelCycle::Switched { warning } => ModelCycle::Switched { warning },
            runtime::ModelCycle::OneScoped => ModelCycle::OneScoped,
            runtime::ModelCycle::OneAvailable => ModelCycle::OneAvailable,
        })
    }

    fn set_steering_mode(&mut self, mode: &str) -> Result<()> {
        let mode = runtime::parse_queue_mode(mode).ok_or_else(|| {
            anyhow::anyhow!("unknown queue mode `{mode}`: expected `all` or `one-at-a-time`")
        })?;
        Chat::set_steering_mode(self, mode);
        Ok(())
    }

    fn set_follow_up_mode(&mut self, mode: &str) -> Result<()> {
        let mode = runtime::parse_queue_mode(mode).ok_or_else(|| {
            anyhow::anyhow!("unknown queue mode `{mode}`: expected `all` or `one-at-a-time`")
        })?;
        Chat::set_follow_up_mode(self, mode);
        Ok(())
    }

    async fn set_plan(&mut self, on: bool) -> Result<()> {
        Chat::set_plan(self, on).await
    }

    async fn set_vibe(&mut self, on: bool) -> Result<()> {
        Chat::set_vibe(self, on).await
    }

    async fn set_subagents(&mut self, on: bool) -> Result<()> {
        Chat::set_subagents(self, on).await
    }

    fn set_plan_running(&self, on: bool) -> Result<()> {
        Chat::set_plan_running(self, on)
    }

    fn set_vibe_running(&self, on: bool) -> Result<()> {
        Chat::set_vibe_running(self, on)
    }

    fn set_subagents_running(&self, on: bool) -> Result<()> {
        Chat::set_subagents_running(self, on)
    }

    fn set_profile_running(&self, name: &str, save: bool) -> Result<Value> {
        Chat::set_profile_running(self, name, save)
    }

    async fn set_profile(&mut self, name: &str, save: bool) -> Result<Value> {
        let switched = Chat::set_profile(self, name, save).await?;
        Ok(to_value(switched)?)
    }

    fn set_label(&self, id: &str, label: Option<&str>) -> Result<Option<String>> {
        Chat::set_label(self, id, label)
    }

    fn set_session_name(&self, name: &str) -> Result<String> {
        Chat::set_session_name(self, name)
    }

    fn set_session_title(&self, text: &str) -> Result<String> {
        Chat::set_session_title(self, text)
    }

    fn freeze(&self, op: Freeze) -> Result<Option<String>> {
        Chat::limit_writes(self, op)
    }

    async fn reload(&mut self) -> Result<Value> {
        let outcome = Chat::reload(self).await?;
        Ok(to_value(outcome)?)
    }

    fn reload_running(&self) -> Result<Value> {
        Ok(to_value(Chat::reload_running(self))?)
    }

    async fn new_session(&mut self) -> Result<()> {
        Chat::new_session(self).await
    }

    async fn new_session_with_parent(&mut self, parent: &str) -> Result<()> {
        Chat::new_session_with_parent(self, parent).await
    }

    async fn switch_session(&mut self, session: &str) -> Result<()> {
        Chat::switch_session(self, session).await
    }

    async fn delete_session(&mut self) -> Result<Vec<PathBuf>> {
        Chat::delete_session(self).await
    }

    async fn search_session_files(&self, query: &str, all_projects: bool) -> Result<Value> {
        let picker = Chat::session_picker_settings(self);
        let scope = self.session_search_scope();
        let root = self.sessions_root().to_path_buf();
        let dir = Chat::session_dir(self).to_path_buf();
        let query = query.to_owned();
        on_blocking_pool(move || {
            let parsed = Query::parse(&query);
            let listings = SessionListing::in_project_dirs(&root, &dir, all_projects);
            let scope_dir = (!all_projects).then_some(dir.as_path());
            let (paths, indexed, catching_up) = match scope {
                Some(scope) => {
                    let archive = scope.search.open()?;
                    let unread = scope.search.unread(&archive)?;
                    (
                        matching_paths(
                            Some(&archive),
                            &parsed,
                            &listings,
                            scope_dir,
                            &picker.search_roles,
                        )?,
                        true,
                        unread.left_out > 0,
                    )
                }
                None => (
                    matching_paths(None, &parsed, &listings, scope_dir, &picker.search_roles)?,
                    false,
                    false,
                ),
            };
            Ok(json!({"query": query, "paths": paths, "indexed": indexed, "catchingUp": catching_up}))
        })
        .await
    }

    async fn preview_session_file(&self, path: &Path, query: Option<&str>) -> Result<Value> {
        let root = self.sessions_root().to_path_buf();
        let picker = Chat::session_picker_settings(self);
        let scope = self.session_search_scope();
        let path = path.to_path_buf();
        let query = query.map(str::to_owned);
        on_blocking_pool(move || {
            under_root(&root, &path)?;
            let archive = scope.map(|scope| scope.search.open()).transpose()?;
            let conn = archive.as_ref();
            let lines = tail(
                conn,
                &path,
                &picker.search_roles,
                picker.preview_messages,
                picker.preview_chars,
            )?;
            let hit = match query
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                Some(text) => hit_line(
                    conn,
                    &path,
                    &Query::parse(text),
                    &picker.search_roles,
                    picker.preview_chars,
                )?,
                None => None,
            };
            Ok(json!({
                "path": path,
                "lines": lines.iter().map(preview_json).collect::<Vec<_>>(),
                "hit": hit.as_ref().map(preview_json),
            }))
        })
        .await
    }

    fn rename_session_file(&self, path: &Path, name: &str) -> Result<String> {
        under_sessions_root(self, path)?;
        store::rename_session_file(path, name)
    }

    fn delete_session_file(&self, path: &Path) -> Result<Vec<PathBuf>> {
        under_sessions_root(self, path)?;
        store::delete_session_file(path)
    }

    fn clone_session(&self) -> Result<Option<PathBuf>> {
        Chat::clone_session(self)
    }

    fn copy_session(&self) -> Result<Option<PathBuf>> {
        Chat::copy_session(self)
    }

    fn fork(&self, id: &str) -> Result<Option<String>> {
        Chat::fork(self, id)
    }

    fn export(&self, output: Option<&Path>) -> Result<PathBuf> {
        Chat::export(self, output)
    }

    fn promote_follow_up(&self) -> bool {
        Chat::promote_follow_up(self)
    }

    fn clear_queues(&self) -> (Vec<String>, Vec<String>) {
        Chat::clear_queues(self)
    }

    fn clear_queued(&self, steering: &[String], follow_up: &[String]) -> (Vec<String>, Vec<String>) {
        Chat::clear_queued(self, steering, follow_up)
    }

    fn steer_images(&self, text: &str, images: Vec<ImageContent>, force: bool, id: Option<&str>) -> Result<String> {
        let queued = Chat::steer_images(self, text, images, force)?;
        Ok(Chat::track_queued(self, true, id, queued))
    }

    fn follow_up_images(&self, text: &str, images: Vec<ImageContent>) -> Result<String> {
        let queued = Chat::follow_up_images(self, text, images)?;
        Ok(Chat::track_queued(self, false, None, queued))
    }

    fn queue_typed_note(&self, note: String) {
        Chat::queue_typed_note(self, note)
    }

    fn clear_typed_notes(&self) {
        Chat::clear_typed_notes(self)
    }

    fn clear_queued_ids(&self, steering: &[String], follow_up: &[String]) -> (Vec<String>, Vec<String>) {
        Chat::clear_queued_ids(self, steering, follow_up)
    }

    async fn send_images_from(
        &self,
        source: PromptSource,
        text: &str,
        images: Vec<ImageContent>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        Chat::send_images_from(self, source, text, images, cancel, on_event)
            .await
            .map(failed)
    }

    async fn send_messages(
        &self,
        messages: Vec<Message>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        Chat::send_messages(self, messages, cancel, on_event)
            .await
            .map(failed)
    }

    async fn next_completion(&self) -> Vec<Message> {
        Chat::next_completion(self).await
    }

    async fn run_extension_command(
        &self,
        name: &str,
        args: &str,
        cancel: &CancellationToken,
    ) -> Result<CommandReply> {
        Chat::run_extension_command(self, name, args, cancel).await
    }
}

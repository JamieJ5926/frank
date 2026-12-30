//! The `preview` tool: the model shows the user a bordered card that loops one fx preset over a
//! sample widget. The card is an ask picker whose approve key answers `approved` and whose deny
//! key answers `rejected`; the tool result is that word. A reply the user typed instead, at the
//! picker or on the ask's inbox item, is the tool result as typed.
//! Lifted from `frank-coding` at cd5a1377ec8 (`src/tools/preview.rs`). Paths and the generic entry
//! and sender accessor are the only changes.

use anyhow::{Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{
    Answer, AskOption, JsonObject, Question, TextContent, Tool, ToolName, UserContent,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::host::{AskSender, LaneHost};
use crate::tools::ask::AskRequest;
use frank_settings::fx::BUILTIN_PRESETS;
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};

pub const NAME: ToolName = ToolName::new("preview");

pub fn entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C, H: LaneHost>(env: &ToolEnv<'_, C, H>) -> anyhow::Result<Option<ToolDefinition>> {
    let Some(sender) = env.host.services.ask() else {
        return Ok(None);
    };
    Ok(Some(ToolDefinition {
        tool: Box::new(PreviewTool {
            definition: Tool {
                name: NAME.as_str().to_owned(),
                description: DESCRIPTION.trim_end().to_owned(),
                parameters: parameters(),
            },
            sender: sender.clone(),
            aborted: env.text.common.aborted.clone(),
        }),
        prompt_snippet: None,
    }))
}

const DESCRIPTION: &str = include_str!("../../../../assets/prompts/preview_tool.md");

#[derive(Deserialize)]
struct Params {
    preset: String,
}

pub struct PreviewTool {
    definition: Tool,
    sender: AskSender,
    aborted: String,
}

impl PreviewTool {
    async fn run(
        &self,
        call_id: &str,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let Params { preset } =
            Params::deserialize(args).map_err(|error| anyhow!(error.to_string()))?;
        if preset.is_empty() || !BUILTIN_PRESETS.iter().any(|(name, ..)| *name == preset) {
            return Ok(AgentToolResult::error(format!(
                "preview: `{preset}` is not a built-in fx preset"
            )));
        }

        let (reply, answered) = tokio::sync::oneshot::channel();
        let request = AskRequest {
            id: call_id.to_owned(),
            questions: vec![Question {
                id: "preview".to_owned(),
                question: "sample widget".to_owned(),
                options: vec![
                    AskOption {
                        label: "approved".to_owned(),
                        description: None,
                    },
                    AskOption {
                        label: "rejected".to_owned(),
                        description: None,
                    },
                ],
                multi: false,
                recommended: None,
                detail: None,
                picture: None,
                read: None,
            }],
            reply,
            // Empty: no typed answer. The result is one of the two words, so typed text would be lost.
            other_label: String::new(),
            preview: Some(preset),
        };
        if self.sender.send(request).is_err() {
            bail!(self.aborted.clone());
        }
        let answers: Vec<Answer> = tokio::select! {
            answers = answered => match answers {
                Ok(answers) => answers,
                Err(_) => bail!(self.aborted.clone()),
            },
            () = cancel.cancelled() => bail!(self.aborted.clone()),
        };
        let approved = answers
            .iter()
            .any(|answer| answer.selected.iter().any(|label| label == "approved"));
        let text = if approved {
            "approved".to_owned()
        } else {
            answers
                .into_iter()
                .find_map(|answer| answer.custom.filter(|typed| !typed.trim().is_empty()))
                .unwrap_or_else(|| "rejected".to_owned())
        };
        Ok(AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: None,
            is_error: false,
            terminate: false,
        })
    }
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "preset": {
                "type": "string",
                "description": "The name of a built-in fx preset, such as `fade300` or `slide`."
            }
        },
        "required": ["preset"],
        "additionalProperties": false
    })
}

impl AgentTool for PreviewTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(call_id, args, cancel))
    }
}

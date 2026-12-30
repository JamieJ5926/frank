use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use frank_ai::catalog::ModelRow;
use frank_ai::{credentials, endpoint};
use frank_fs::path_utils::resolve_to_cwd;
use frank_sandbox::Sandbox;
use frank_tool_api::output::text_result;
use frank_tool_api::path_refusal::PathRefusal;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_tools::write::ToolAllowlist;
use frank_types::{JsonObject, Tool, ToolName};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub const GENERATE_IMAGE: ToolName = ToolName::new("generate_image");
pub const TTS: ToolName = ToolName::new("tts");

/// The `tts` text limit when the row sets no `maxInputChars`.
const DEFAULT_TTS_MAX_CHARS: u32 = 15000;
#[derive(Clone, Copy)]
pub enum Kind {
    Image,
    Speech,
}

/// The seconds one call of `kind` may run, from the `media.imageTimeoutSecs` and
/// `media.speechTimeoutSecs` settings.
pub fn timeout_secs_for(kind: Kind, image: u64, speech: u64) -> u64 {
    match kind {
        Kind::Image => image,
        Kind::Speech => speech,
    }
}

pub struct MediaTool {
    kind: Kind,
    timeout_secs: u64,
    row: ModelRow,
    cwd: PathBuf,
    scratch: PathBuf,
    sandbox: Sandbox,
    allow: ToolAllowlist,
    /// The caller's refuser; `tts` refuses an `output_path` it names.
    index: Option<Arc<dyn PathRefusal>>,
    definition: Tool,
}

impl MediaTool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        kind: Kind,
        timeout_secs: u64,
        row: ModelRow,
        cwd: &Path,
        scratch: &Path,
        sandbox: &Sandbox,
        allow: ToolAllowlist,
        index: Option<Arc<dyn PathRefusal>>,
    ) -> Result<Self> {
        let selector = row.model.key().to_string();
        let expected = match kind {
            Kind::Image => "openai-images",
            Kind::Speech => "openai-speech",
        };
        if row.credential_command.is_empty() {
            bail!("media model {selector} needs a credentialCommand");
        }
        if row.model.api != expected {
            bail!("media model {selector} must use api {expected}");
        }
        let tts_limit = row.model.max_input_chars.unwrap_or(DEFAULT_TTS_MAX_CHARS);
        let (name, description, parameters) = match kind {
            Kind::Image => (
                "generate_image",
                "Generate an image and save it to a temporary file.",
                json!({"type":"object","properties":{"subject":{"type":"string","description":"The main subject of the image. Required."},"action":{"type":"string","description":"What the subject is doing."},"scene":{"type":"string","description":"The setting or background of the image."},"composition":{"type":"string","description":"How the frame is arranged, such as framing or camera angle."},"lighting":{"type":"string","description":"The light quality and direction in the image."},"style":{"type":"string","description":"The artistic style or medium to render in."},"text":{"type":"string","description":"Text to show in the image."},"image_size":{"type":"string","enum":["1024x1024","1536x1024","1024x1536"],"description":"Output size: square, landscape (1536x1024), or portrait (1024x1536). Omit for the provider default."}},"required":["subject"]}),
            ),
            Kind::Speech => (
                "tts",
                "Generate speech audio and save it to output_path.",
                json!({"type":"object","properties":{"text":{"type":"string","minLength":1,"maxLength":tts_limit,"description":"The text to speak. Must be non-empty and within the model's input character limit."},"voice_id":{"type":"string","description":"The provider voice to speak with. Omit to use the provider's default voice."},"language":{"type":"string","description":"Accepted but not used; the speech request does not send a language."},"output_path":{"type":"string","description":"Where to save the audio. A .wav path writes WAV; any other path writes MP3. Relative paths resolve against the working directory."}},"required":["text","output_path"]}),
            ),
        };
        Ok(Self {
            kind,
            timeout_secs,
            row,
            cwd: cwd.to_owned(),
            scratch: scratch.to_owned(),
            sandbox: sandbox.clone(),
            allow,
            index,
            definition: Tool {
                name: name.into(),
                description: description.into(),
                parameters,
            },
        })
    }

    async fn run(&self, args: &JsonObject, cancel: &CancellationToken) -> Result<AgentToolResult> {
        self.allow.check(&self.definition.name)?;
        let required = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .with_context(|| format!("{} needs {key}", self.definition.name))
        };
        let (path, body, output) = match self.kind {
            Kind::Image => {
                let mut prompt = required("subject")?.to_owned();
                for key in [
                    "action",
                    "scene",
                    "composition",
                    "lighting",
                    "style",
                    "text",
                ] {
                    if let Some(value) = args.get(key).and_then(Value::as_str) {
                        prompt.push_str(&format!("\n{key}: {value}"));
                    }
                }
                let mut body =
                    json!({"model":self.row.model.id,"prompt":prompt,"response_format":"b64_json"});
                if let Some(size) = args.get("image_size").and_then(Value::as_str) {
                    body["size"] = json!(size);
                }
                ("images/generations", body, None)
            }
            Kind::Speech => {
                let text = required("text")?;
                let limit = self
                    .row
                    .model
                    .max_input_chars
                    .unwrap_or(DEFAULT_TTS_MAX_CHARS);
                if text.encode_utf16().count() > limit as usize {
                    bail!("tts text exceeds {limit} characters");
                }
                let path = required("output_path")?;
                self.sandbox.check_write(path)?;
                let output = resolve_to_cwd(path, &self.cwd)?;
                if let Some(index) = &self.index {
                    index.refuse(&output)?;
                }
                let codec = if path.to_ascii_lowercase().ends_with(".wav") {
                    "wav"
                } else {
                    "mp3"
                };
                let mut body =
                    json!({"model":self.row.model.id,"input":text,"response_format":codec});
                if let Some(voice) = args.get("voice_id").and_then(Value::as_str) {
                    body["voice"] = json!(voice);
                }
                ("audio/speech", body, Some(output))
            }
        };
        let key = credentials::api_key_for(&self.row, None).await?;
        let request = endpoint::client()
            .post(endpoint::url(&self.row.model, path))
            .headers(endpoint::headers(&self.row.model, &key, None)?)
            .json(&body);
        let response = tokio::select! { _ = cancel.cancelled() => bail!("media request cancelled"), result = request.send() => result? };
        let status = response.status();
        let bytes = tokio::select! { _ = cancel.cancelled() => bail!("media request cancelled"), result = response.bytes() => result? };
        if !status.is_success() {
            bail!(
                "media provider returned {status}: {}",
                String::from_utf8_lossy(&bytes)
            );
        }
        match output {
            Some(path) => {
                tokio::fs::write(&path, &bytes)
                    .await
                    .with_context(|| format!("writing {}", path.display()))?;
                Ok(text_result(format!(
                    "Saved {} bytes to {} (model={}/{}).",
                    bytes.len(),
                    path.display(),
                    self.row.model.provider,
                    self.row.model.id
                )))
            }
            None => {
                let response: Value = serde_json::from_slice(&bytes)?;
                let images = response
                    .get("data")
                    .and_then(Value::as_array)
                    .context("image response has no data array")?;
                tokio::fs::create_dir_all(&self.scratch).await?;
                let mut paths = Vec::new();
                for image in images {
                    let data = image
                        .get("b64_json")
                        .and_then(Value::as_str)
                        .context("image response has no b64_json")?;
                    let path = self
                        .scratch
                        .join(format!("frank-image-{}.png", uuid::Uuid::new_v4()));
                    tokio::fs::write(&path, STANDARD.decode(data)?).await?;
                    paths.push(path.display().to_string());
                }
                Ok(text_result(if paths.is_empty() {
                    "No image data returned.".to_owned()
                } else {
                    format!(
                        "Model: {}/{}\n{}",
                        self.row.model.provider,
                        self.row.model.id,
                        paths.join("\n")
                    )
                }))
            }
        }
    }
}

impl AgentTool for MediaTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }
    fn timeout(&self) -> Option<Duration> {
        Some(Duration::from_secs(self.timeout_secs.max(1)))
    }
    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(args, cancel))
    }
}


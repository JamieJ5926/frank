//! Agent Client Protocol client: spawns an external agent over stdio and sends it prompts.
//!
//! Transport is newline-delimited JSON-RPC 2.0 on the child's stdin and stdout.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};

/// The agent program and its arguments, e.g. `my-agent acp`.
pub struct AgentCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// The result of one `session/prompt`: its stop reason and the agent's reply text.
pub struct PromptOutcome {
    pub stop_reason: String,
    pub text: String,
}

/// A running agent process and its JSON-RPC connection. The child is killed on drop.
pub struct AcpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Drains the child's stderr on a thread so the child never blocks on a full pipe.
    stderr: Option<JoinHandle<String>>,
    next_id: u64,
    /// Reply text collected from `agent_message_chunk` notifications.
    text: String,
}

impl AcpClient {
    pub fn spawn(cmd: &AgentCommand, cwd: &Path) -> Result<Self> {
        let mut child = Command::new(&cmd.program)
            .args(&cmd.args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to spawn agent `{}`", cmd.program))?;
        let stdin = child.stdin.take().context("agent stdin is not piped")?;
        let stdout = child.stdout.take().context("agent stdout is not piped")?;
        let mut stderr = child.stderr.take().context("agent stderr is not piped")?;
        let stderr = thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        });
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            stderr: Some(stderr),
            next_id: 1,
            text: String::new(),
        })
    }

    pub fn initialize(&mut self) -> Result<Value> {
        self.request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
    }

    pub fn new_session(&mut self, cwd: &Path) -> Result<String> {
        let cwd = cwd.to_str().context("session cwd is not valid UTF-8")?;
        let result = self.request("session/new", json!({"cwd": cwd, "mcpServers": []}))?;
        result["sessionId"]
            .as_str()
            .map(str::to_owned)
            .context("session/new result has no sessionId")
    }

    pub fn prompt(&mut self, session_id: &str, text: &str) -> Result<PromptOutcome> {
        self.text.clear();
        let result = self.request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": text}],
            }),
        )?;
        let stop_reason = result["stopReason"]
            .as_str()
            .context("session/prompt result has no stopReason")?
            .to_owned();
        Ok(PromptOutcome {
            stop_reason,
            text: std::mem::take(&mut self.text),
        })
    }

    /// Sends one request and returns its `result`, handling agent traffic that arrives first.
    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        loop {
            let message = self.read()?;
            let has_method = message.get("method").is_some();
            match (message.get("id"), has_method) {
                // A request from the agent: we expose no client methods, so refuse it.
                (Some(request_id), true) => {
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "error": {"code": -32601, "message": "method not found"},
                    });
                    self.write(&reply)?;
                }
                // A notification: keep only the answer text.
                (None, true) => self.record_chunk(&message),
                (Some(response_id), false) if response_id == &json!(id) => {
                    if let Some(error) = message.get("error") {
                        let text = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown error");
                        return Err(anyhow!("agent error on `{method}`: {text}"));
                    }
                    return message
                        .get("result")
                        .cloned()
                        .ok_or_else(|| anyhow!("response to `{method}` has no result"));
                }
                _ => {}
            }
        }
    }

    fn record_chunk(&mut self, message: &Value) {
        if message["method"] != "session/update" {
            return;
        }
        let update = &message["params"]["update"];
        if update["sessionUpdate"] != "agent_message_chunk" {
            return;
        }
        if let Some(text) = update["content"]["text"].as_str() {
            self.text.push_str(text);
        }
    }

    fn write(&mut self, message: &Value) -> Result<()> {
        if writeln!(self.stdin, "{message}").is_err() {
            return Err(self.exited("failed to write to agent stdin"));
        }
        self.stdin.flush().context("failed to flush agent stdin")
    }

    fn read(&mut self) -> Result<Value> {
        let mut line = String::new();
        loop {
            line.clear();
            if self
                .stdout
                .read_line(&mut line)
                .context("failed to read agent stdout")?
                == 0
            {
                return Err(self.exited("agent exited before responding"));
            }
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                return serde_json::from_str(trimmed).context("agent sent invalid JSON");
            }
        }
    }
}

impl AcpClient {
    /// Ends the child and builds an error for `what`, carrying whatever the child wrote to stderr.
    fn exited(&mut self, what: &str) -> anyhow::Error {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let stderr = self
            .stderr
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        let detail = stderr.trim();
        if detail.is_empty() {
            anyhow!("{what}")
        } else {
            anyhow!("{what}: {detail}")
        }
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

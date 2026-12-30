//! `frank-github`: a read-only wrapper over the authenticated `gh` CLI. It views issues and pull
//! requests, reads PR diffs and searches issues and PRs, and nothing else.
//!
//! `gh` runs in the cwd the extension process was started in, which is the session cwd, so the
//! extension names no directory of its own. `GH_PROMPT_DISABLED=1` and `GH_PAGER=cat` keep `gh`
//! from prompting or paging. A `notifications/cancelled` from the host aborts the call, which drops
//! the `gh` child (`kill_on_drop`). `gh` output over the cap is refused, not kept. The cap is the env
//! key `FRANK_GITHUB_MAX_OUTPUT_BYTES` (default 1048576). With no args it serves the extension wire.

use std::process::Stdio;

use frank_ext::{
    Extension, Host, JsonObject, Manifest, Tool, ToolCall, ToolResult, error_result, serve,
    text_result,
};
use frank_ext_wire as _;
use frank_types as _;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// Most output each of `gh`'s stdout and stderr may write before the call is refused: the env key
/// `FRANK_GITHUB_MAX_OUTPUT_BYTES`, a whole number, unset meaning 1 MiB.
fn output_cap() -> Result<u64, String> {
    const KEY: &str = "FRANK_GITHUB_MAX_OUTPUT_BYTES";
    match std::env::var(KEY) {
        Ok(value) => value
            .parse()
            .map_err(|_| format!("{KEY} must be a whole number, got `{value}`")),
        Err(std::env::VarError::NotPresent) => Ok(1 << 20),
        Err(std::env::VarError::NotUnicode(value)) => Err(format!(
            "{KEY} must be a whole number, got `{}`",
            value.to_string_lossy()
        )),
    }
}

struct Github;

impl Extension for Github {
    fn manifest(&self) -> Manifest {
        Manifest::new("github").tool(Tool {
            name: "github".to_owned(),
            description: "View GitHub issues, pull requests, PR diffs, or search issues and pull requests using the authenticated gh CLI.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "op": {"type": "string", "enum": ["issue_view", "pr_view", "pr_diff", "search_issues", "search_prs"], "description": "issue_view, pr_view and pr_diff read number; search_issues and search_prs read query."},
                    "repo": {"type": "string", "description": "Optional owner/repository override."},
                    "number": {"type": "string", "description": "Issue or PR number, or a GitHub URL."},
                    "query": {"type": "string", "description": "Search query."}
                },
                "required": ["op"],
                "additionalProperties": false
            }),
        })
    }

    async fn call_tool(&self, call: ToolCall, _host: Host) -> ToolResult {
        match run(&call.arguments).await {
            Ok(text) => text_result(text),
            Err(message) => error_result(message),
        }
    }
}

async fn run(args: &JsonObject) -> Result<String, String> {
    let cap = output_cap()?;
    let get = |key: &str| args.get(key).and_then(Value::as_str);
    let op = get("op").ok_or_else(|| "github requires `op`".to_owned())?;
    let mut cli: Vec<String> = match op {
        "issue_view" | "pr_view" | "pr_diff" => {
            let number = get("number")
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
                .ok_or_else(|| format!("{op} requires a valid `number`"))?;
            let kind = if op == "issue_view" { "issue" } else { "pr" };
            let action = if op == "pr_diff" { "diff" } else { "view" };
            vec![kind.into(), action.into(), number.into()]
        }
        "search_issues" | "search_prs" => {
            let query = get("query")
                .filter(|s| !s.trim().is_empty() && !s.starts_with('-'))
                .ok_or_else(|| format!("{op} requires a nonempty `query`"))?;
            let kind = if op == "search_issues" {
                "issues"
            } else {
                "prs"
            };
            vec!["search".into(), kind.into(), query.into()]
        }
        _ => return Err(format!("unsupported github operation `{op}`")),
    };
    if let Some(repo) = get("repo") {
        if repo.is_empty() || repo.starts_with('-') {
            return Err("invalid repository".to_owned());
        }
        cli.extend(["--repo".into(), repo.into()]);
    }
    let mut child = Command::new("gh")
        .args(&cli)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_PAGER", "cat")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("failed to start gh: {e}"))?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "gh has no stdout pipe".to_owned())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "gh has no stderr pipe".to_owned())?;
    // Both pipes are read in this future, so `gh` never blocks on a full pipe. An over-long pipe ends
    // the call at once, and dropping the child then kills `gh`.
    let (stdout, stderr) = tokio::try_join!(
        read_capped(stdout_pipe, cap),
        read_capped(stderr_pipe, cap)
    )?;
    let status = child.wait().await.map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!(
            "gh failed: {}",
            String::from_utf8_lossy(&stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

fn output_over(cap: u64) -> String {
    format!("gh output is over {cap} bytes")
}

/// Reads a pipe to its end. A pipe with more than `cap` bytes is refused as soon as the cap is
/// passed; the rest is never read.
async fn read_capped<R: AsyncRead + Unpin>(pipe: R, cap: u64) -> Result<Vec<u8>, String> {
    let mut kept = Vec::new();
    pipe.take(cap.saturating_add(1))
        .read_to_end(&mut kept)
        .await
        .map_err(|e| e.to_string())?;
    if kept.len() as u64 > cap {
        return Err(output_over(cap));
    }
    Ok(kept)
}

fn main() -> std::process::ExitCode {
    serve(Github)
}

//! `frank-omfg`: the `/omfg <complaint>` chat command. It submits the forge prompt as one visible user
//! turn, with the complaint and the rules folder filled in. The prompt is `tools/omfg.md` beside this
//! executable, the copy `update.installedScripts` puts there, and it is read on each `/omfg`, so an edit
//! takes effect with no rebuild. The rules folder is the row's `FRANK_OMFG_RULES_DIR` (the agent
//! directory's `rules`); with it unset the command names the key it needs.

use frank_ext::{CommandReply, Extension, Host, Manifest, serve};
use frank_ext_wire as _;
use frank_types as _;
use serde_json as _;
use std::process::ExitCode;
use tokio as _;

const PROMPT_DIR: &str = "tools";
const PROMPT_FILE: &str = "omfg.md";
const RULES_DIR_ENV: &str = "FRANK_OMFG_RULES_DIR";

struct Omfg;

/// Reads the forge prompt from `tools/omfg.md` beside this executable. An error names the path it tried.
fn read_prompt() -> Result<String, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("/omfg cannot find frank-omfg's own path: {error}"))?;
    let path = exe
        .parent()
        .map(|dir| dir.join(PROMPT_DIR).join(PROMPT_FILE))
        .ok_or_else(|| format!("/omfg cannot find the folder of {}", exe.display()))?;
    std::fs::read_to_string(&path)
        .map_err(|error| format!("/omfg cannot read its prompt {}: {error}", path.display()))
}

impl Extension for Omfg {
    fn manifest(&self) -> Manifest {
        Manifest::new("omfg").command(
            "omfg",
            "Forge a stream rule from a complaint to stop a recurring behaviour",
        )
    }

    async fn command(&self, _name: &str, args: &str, _host: Host) -> CommandReply {
        let complaint = args.trim();
        if complaint.is_empty() {
            return CommandReply::Text {
                text: "Usage: /omfg <complaint>".to_owned(),
            };
        }
        let Ok(rules_dir) = std::env::var(RULES_DIR_ENV) else {
            return CommandReply::Text {
                text: "/omfg needs FRANK_OMFG_RULES_DIR in its mcp.json row env: the agent directory's rules folder".to_owned(),
            };
        };
        let template = match read_prompt() {
            Ok(template) => template,
            Err(text) => return CommandReply::Text { text },
        };
        CommandReply::Turn {
            prompt: fill(&template, complaint, &rules_dir),
        }
    }
}

/// Replaces each `{complaint}` and `{rules_dir}` in one pass over the template. Text put in for one
/// placeholder is never scanned for the other, so a complaint that names `{rules_dir}` stays as typed.
fn fill(template: &str, complaint: &str, rules_dir: &str) -> String {
    let mut out = String::with_capacity(template.len() + complaint.len());
    let mut rest = template;
    while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        if let Some(after) = tail.strip_prefix("{complaint}") {
            out.push_str(complaint);
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{rules_dir}") {
            out.push_str(rules_dir);
            rest = after;
        } else {
            out.push('{');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

fn main() -> ExitCode {
    serve(Omfg)
}

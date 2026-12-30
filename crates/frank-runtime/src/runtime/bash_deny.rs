//! The bash deny policy for a caller that runs tools without an agent gate (`frank mcp serve`).
//! It loads the policy the way a session's gate does and answers with the gate's deny verdict.
//! Ask rules and approval modes are not read: such a caller has nobody to ask.

use std::path::PathBuf;

use anyhow::{Result, bail};
use frank_agent::safety_gate::DenyPolicy;
use frank_tool_api::api::ToolDefinition;
use serde_json::{Map, Value};

use super::build::offered_names;
use super::chat_hooks::deny_policy;
use super::setup::Setup;

/// One session's deny policy and the directory its delete targets resolve against.
pub struct BashDeny {
    policy: DenyPolicy,
    cwd: PathBuf,
}

impl BashDeny {
    /// Loads the policy for a session that offers `definitions`. A deny file that is present and
    /// does not parse is an error, as it is for an agent.
    pub fn load(setup: &Setup, definitions: &[ToolDefinition]) -> Result<Self> {
        let policy = deny_policy(&setup.loaded.settings, &setup.cwd, &setup.agent_dir)?
            .offering(&offered_names(definitions, &[]));
        Ok(Self {
            policy,
            cwd: setup.cwd.clone(),
        })
    }

    /// Fails with the policy's message when a `tool` call is a `bash` call the policy denies.
    /// `arguments` is left as it was; it is borrowed mutably so the check copies nothing.
    pub fn check(&self, tool: &str, arguments: &mut Map<String, Value>) -> Result<()> {
        if tool != frank_tools::bash::NAME.as_str() {
            return Ok(());
        }
        let mut args = Value::Object(std::mem::take(arguments));
        let hit = self.policy.deny_hit(tool, &args, &self.cwd);
        if let Some(map) = args.as_object_mut() {
            *arguments = std::mem::take(map);
        }
        match hit {
            Some(reason) => bail!("{reason}"),
            None => Ok(()),
        }
    }
}

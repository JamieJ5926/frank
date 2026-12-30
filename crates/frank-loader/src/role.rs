//! The per-seat value a role folder names, and the TOML files that set it.
//!
//! [`RoleSpec`] is plain data: every field is `None` when no layer set it. [`RoleDir`] parses the
//! four TOML files a role folder holds and folds them onto a base spec with
//! [`crate::merge::merge`], so a folder, a flat `agents/*.md` file and the shipped tree all reach
//! the same shape.

use std::collections::BTreeMap;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};

/// Reasoning effort, matching the `role-pin.ts` effort vocabulary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    /// The wire name, which is also the `ThinkingLevel` name it stands for.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Sandbox posture for a seat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    Inherit,
    Off,
    Worktree,
    Container,
}

/// Permission posture for a seat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionMode {
    ReadOnly,
    Guided,
    Full,
}

/// Role execution tier, constraining model class resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoleTier {
    Worker,
    Judgment,
}

/// The eval kernel a role's `kernel` key names. Frank has no `kernel.toml` and no separate kernel
/// crate, so the two tiers the eval harness can dispatch into are the whole set; the coding
/// harness maps `ipython` onto its settings eval flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KernelTier {
    Rust,
    #[serde(rename = "ipython")]
    IPython,
}

impl KernelTier {
    /// The wire name a role file and the docs use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::IPython => "ipython",
        }
    }
}

/// One hook binding: run `command` when `event` fires.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookBind {
    pub event: String,
    pub command: String,
}

/// Model defaults attached to a role layer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ModelDefaults {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub fallback_chain: Option<Vec<String>>,
    #[serde(default)]
    pub reasoning: Option<Effort>,
}

/// Every per-seat field in one struct. `None` means the layer sets nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RoleSpec {
    pub model: Option<String>,
    pub reasoning: Option<Effort>,
    pub fallback_chain: Option<Vec<String>>,
    pub tools_allow: Option<Vec<String>>,
    pub tools_deny: Option<Vec<String>>,
    pub hooks: Option<Vec<HookBind>>,
    /// The named context files a role reads. `None` keeps the caller's default set.
    pub context: Option<Vec<String>>,
    /// The `## ` sections of the global `AGENTS.md` a role keeps. `None` keeps the whole file.
    pub context_sections: Option<Vec<String>>,
    /// The rule names a role may receive. `None` means no rule, `Some([])` none either.
    pub rules: Option<Vec<String>>,
    /// Whether an append-mode seat receives the always-apply rule pool. `None` means yes.
    pub always_rules: Option<bool>,
    /// The docs pages this role's prompt indexes, replacing the `promptDocs` setting. `None` keeps
    /// the setting.
    pub prompt_docs: Option<Vec<String>>,
    #[serde(default)]
    pub prompt_fragments: Vec<String>,
    pub skills_autoload: Option<Vec<String>>,
    /// The skills resolvable on demand. `None` means the autoload set for a seat; for the root
    /// seat both keys absent means every discovered skill (see `root_skills` in prompt_build).
    pub skills_catalog: Option<Vec<String>>,
    pub playbook: Option<String>,
    pub model_defaults: Option<ModelDefaults>,
    pub width_floor: Option<u32>,
    pub sandbox_mode: Option<SandboxMode>,
    pub permission_mode: Option<PermissionMode>,
    /// A per-tool approval the seat's lanes use in place of `tools.approval`. A tool named here is
    /// Allow, Prompt or Deny for this seat only.
    pub approval: Option<BTreeMap<String, frank_types::ApprovalPolicy>>,
    pub max_tool_calls: Option<u32>,
    /// Wall-clock budget in seconds for the seat's child turn.
    pub wall_secs: Option<u64>,
    /// Model requests the seat's child may send.
    pub requests: Option<u32>,
    pub theme: Option<String>,
    pub tier: Option<RoleTier>,
    pub kernel: Option<KernelTier>,
    /// The `deliverable` a child of this seat gets when its task item names none, one of
    /// [`crate::DELIVERABLE_NAMES`].
    pub deliverable: Option<String>,
}

/// `role.toml`. Every field lands on `RoleSpec` through [`RoleDir::merge_into`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RoleToml {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub fallback_chain: Option<Vec<String>>,
    #[serde(default)]
    pub reasoning: Option<Effort>,
    #[serde(default)]
    pub tier: Option<RoleTier>,
    #[serde(default)]
    pub width_floor: Option<u32>,
    #[serde(default)]
    pub max_tool_calls: Option<u32>,
    #[serde(default)]
    pub wall_secs: Option<u64>,
    #[serde(default)]
    pub requests: Option<u32>,
    #[serde(default)]
    pub sandbox_mode: Option<SandboxMode>,
    #[serde(default)]
    pub permission_mode: Option<PermissionMode>,
    /// A per-tool approval the seat's lanes use in place of `tools.approval`. A tool named here is
    /// Allow, Prompt or Deny for this seat only.
    #[serde(default)]
    pub approval: Option<BTreeMap<String, frank_types::ApprovalPolicy>>,
    #[serde(default)]
    pub playbook: Option<String>,
    #[serde(default)]
    pub model_defaults: Option<ModelDefaults>,
    #[serde(default)]
    pub theme: Option<String>,
    /// Instruction fragment refs, appended through `RoleSpec::prompt_fragments`.
    #[serde(default)]
    pub fragments: Vec<String>,
    /// Context file names this role reads.
    #[serde(default)]
    pub context: Option<Vec<String>>,
    /// The `## ` sections of the global `AGENTS.md` this role keeps.
    #[serde(default)]
    pub context_sections: Option<Vec<String>>,
    /// Rule names this role may receive.
    #[serde(default)]
    pub rules: Option<Vec<String>>,
    /// Whether this role receives the always-apply rule pool (default true).
    #[serde(default)]
    pub always_rules: Option<bool>,
    /// Docs pages this role's prompt indexes, replacing `promptDocs`.
    #[serde(default)]
    pub prompt_docs: Option<Vec<String>>,
    /// The eval kernel this role's children run in.
    #[serde(default)]
    pub kernel: Option<KernelTier>,
    /// The seat's default `deliverable`; a task item's own wins.
    #[serde(default)]
    pub deliverable: Option<String>,
    /// The hook rows the role's children run, merged per event.
    #[serde(default)]
    pub hooks: Option<Vec<HookBind>>,
    /// The base seat this role folds onto, by name. The loader follows the chain, see
    /// [`crate::folder`].
    #[serde(default)]
    pub extends: Option<String>,
}

/// `tools.toml`. `allow` and `deny` are `None` when the key is absent; an explicit empty list is
/// `Some([])`, which denies every tool for `allow`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ToolsToml {
    #[serde(default)]
    pub allow: Option<Vec<String>>,
    #[serde(default)]
    pub deny: Option<Vec<String>>,
}

/// `skills.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SkillsToml {
    #[serde(default)]
    pub autoload: Option<Vec<String>>,
    #[serde(default)]
    pub catalog: Option<Vec<String>>,
    #[serde(default, deserialize_with = "refuse_on_demand")]
    pub on_demand: Vec<String>,
}

/// One extension source a role loads (`extensions.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ExtensionSource {
    pub source: String,
}

/// `extensions.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ExtensionsToml {
    #[serde(default, deserialize_with = "refuse_extensions")]
    pub extensions: Vec<ExtensionSource>,
}

/// The four role-folder TOML files, parsed from text.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RoleDir {
    pub role: RoleToml,
    pub tools: ToolsToml,
    pub skills: SkillsToml,
    pub extensions: ExtensionsToml,
}

impl RoleDir {
    /// Parse the four TOML texts. An empty string is an unset file.
    pub fn from_strs(
        role: &str,
        tools: &str,
        skills: &str,
        extensions: &str,
    ) -> Result<Self, toml::de::Error> {
        Ok(Self {
            role: parse_optional(role)?,
            tools: parse_optional(tools)?,
            skills: parse_optional(skills)?,
            extensions: parse_optional(extensions)?,
        })
    }

    /// The partial spec these files name, folded onto `base` through
    /// [`crate::merge::merge`]. Relative fragment paths are resolved by the reader that owns
    /// `base_dir`.
    pub fn merge_into(&self, base: &RoleSpec) -> RoleSpec {
        let partial = RoleSpec {
            model: self.role.model.clone(),
            reasoning: self.role.reasoning.clone(),
            fallback_chain: self.role.fallback_chain.clone(),
            tools_allow: self.tools.allow.clone(),
            tools_deny: self.tools.deny.clone(),
            context: self.role.context.clone(),
            context_sections: self.role.context_sections.clone(),
            rules: self.role.rules.clone(),
            always_rules: self.role.always_rules,
            prompt_docs: self.role.prompt_docs.clone(),
            prompt_fragments: self.role.fragments.clone(),
            skills_autoload: self.skills.autoload.clone(),
            skills_catalog: self.skills.catalog.clone(),
            playbook: self.role.playbook.clone(),
            model_defaults: self.role.model_defaults.clone(),
            width_floor: self.role.width_floor,
            sandbox_mode: self.role.sandbox_mode.clone(),
            permission_mode: self.role.permission_mode.clone(),
            approval: self.role.approval.clone(),
            max_tool_calls: self.role.max_tool_calls,
            wall_secs: self.role.wall_secs,
            requests: self.role.requests,
            theme: self.role.theme.clone(),
            tier: self.role.tier,
            kernel: self.role.kernel,
            deliverable: self.role.deliverable.clone(),
            hooks: self.role.hooks.clone(),
        };
        crate::merge::merge(base, &partial)
    }
}

/// `on_demand` is read nowhere yet, so a non-empty list is refused rather than ignored.
fn refuse_on_demand<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    refuse_unsupported(deserializer, "on_demand")
}

/// `extensions` is read nowhere yet, so a non-empty list is refused rather than ignored.
fn refuse_extensions<'de, D>(deserializer: D) -> Result<Vec<ExtensionSource>, D::Error>
where
    D: Deserializer<'de>,
{
    refuse_unsupported(deserializer, "extensions")
}

fn refuse_unsupported<'de, D, T>(deserializer: D, key: &str) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let items = Vec::<T>::deserialize(deserializer)?;
    if items.is_empty() {
        Ok(items)
    } else {
        Err(<D::Error as de::Error>::custom(format!(
            "`{key}` is not supported yet; remove the key or leave it empty"
        )))
    }
}

fn parse_optional<T: serde::de::DeserializeOwned + Default>(
    text: &str,
) -> Result<T, toml::de::Error> {
    if text.trim().is_empty() {
        Ok(T::default())
    } else {
        toml::from_str(text)
    }
}


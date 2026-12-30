//! Role folders, seats and profiles: how Frank finds and loads the static inputs that shape an
//! agent run.
//!
//! A role is one folder of five files, `roles/<role>/{agent.md,role.toml,tools.toml,skills.toml,
//! extensions.toml}`. `agent.md` holds the seat body and its defaults; the four TOML files fold
//! onto those defaults through one merge rule ([`merge::merge`]). A flat `agents/<role>.md` file is
//! the import path this replaces: it becomes a role folder holding only `agent.md`, so one merge
//! path serves both. The shipped seats, briefs and base profile are not in the binary: `frank init`
//! copies them from the seed directory with [`seed::copy_missing`].
//!
//! This crate takes the role-directory and agent readers and the rule readers of the earlier loader,
//! the role types and merge rules of the earlier role crate, and the seat loader of `frank-loader/src/seat.rs`, into
//! one place, so the coding harness reads role inputs through a loader instead of through its own
//! modules. Skills, rules and context files are here; profiles follow in a later unit.

pub mod brief;
mod seed_stale;
pub mod context;
pub mod files;
mod folder;
pub mod frontmatter;
pub mod hosts;
pub mod manifest;
mod merge;
pub mod models;
pub mod playbook;
pub mod playbook_roles;
pub mod playbook_header;
pub mod plugins;
pub mod profile;
pub mod prompt;
mod role;
pub mod rules;
mod seat;
pub mod tool_scope;
pub mod seed;
pub mod skills;
pub mod template;
pub mod workflow_check;
pub mod write;

pub use files::{DELIVERABLE_NAMES, ROLE_FILES, RoleTexts};
pub use folder::{RETIRED_SEATS, FileProvenance, RoleFolder, RoleRoots, Sources, fold_extends, retired_notice, scan};
pub use frontmatter::Frontmatter;
pub use merge::merge;
pub use role::{
    Effort, ExtensionSource, ExtensionsToml, HookBind, KernelTier, ModelDefaults, PermissionMode,
    RoleDir, RoleSpec, RoleTier, RoleToml, SandboxMode, SkillsToml, ToolsToml,
};
pub use seat::{AgentFile, Offer, PersonaMode, Seat, SeatSource, Seats, Spawns};

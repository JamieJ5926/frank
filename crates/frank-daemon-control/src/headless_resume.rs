//! The CLI's session selection as an `OpenRequest`, so `frank daemon send` asks the daemon for the
//! session the flags name without opening a `Chat` itself.
//!
//! Source: old Frank `crates/frank_chat/src/headless_resume.rs` (491 lines) for the flag-to-session
//! mapping only. The run-record notes that file also carried are gone: v2 keeps no run record.

use std::path::PathBuf;

use frank_runtime::runtime::setup::{ROOT_ROLE, Setup, names_session_file};
use frank_settings::Settings;
use frank_rpc::commands::open::OpenRequest;
use frank_rpc::protocol::Target;

use crate::session_ctl::SendOptions;

/// The session a daemon command opens: `--new` a new one, `--session` a file path or a name, else
/// `--continue`, else a new one. The launch flags of `options` ride along; the daemon decides which
/// of them apply to a session it already holds (see `Registry::open_request`).
pub fn open_request(setup: &Setup, trust_override: Option<bool>, options: &SendOptions) -> OpenRequest {
    OpenRequest {
        interactive: false,
        cwd: setup.cwd.clone(),
        max_bytes: None,
        target: if options.new {
            Target::New
        } else {
            match options.session.as_deref() {
                Some(path) if names_session_file(path) => Target::Path {
                    path: PathBuf::from(path),
                },
                Some(name) => Target::Id {
                    id: name.to_owned(),
                },
                None if options.continue_session => Target::Continue,
                None => Target::New,
            }
        },
        session_dir: None,
        session_id: None,
        no_session: false,
        model: options.model.clone().or_else(|| model(setup)),
        // The flag the person gave, never what this process worked out: the daemon records a named trust
        // and builds under it again after a restart. The safe floor loads no project.
        trust: frank_settings::safe::active().then_some(false).or(trust_override),
        thinking: options.thinking,
        approval_mode: options.approval_mode,
        name: options.name.clone(),
        profile: options
            .profile
            .clone()
            .or_else(|| setup.profile_override.clone()),
        build: None,
        enabled_models: None,
        no_context_files: false,
        no_skills: false,
        no_prompt_templates: false,
        no_themes: false,
        no_extensions: false,
        no_mcp: false,
        offline: false,
        mcp_servers: Vec::new(),
    }
}

/// `defaultModel`, which a project settings file may set and the daemon cannot read for this
/// directory. A `chain` route chooses the opening model instead when it is set, so that case is
/// left to the daemon. So is a profile with a `root` row: an explicit model here would read to the
/// daemon as a launch override and beat the profile's row.
fn model(setup: &Setup) -> Option<String> {
    let settings: &Settings = &setup.loaded.settings;
    let profile_names_root = setup
        .selected_profile()
        .profile
        .models
        .contains_key(ROOT_ROLE);
    match settings.chain {
        Some(_) => None,
        None if profile_names_root => None,
        None => settings.default_model.clone(),
    }
}

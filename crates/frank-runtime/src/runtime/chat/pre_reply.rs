//! The root chat's pre-reply step: the principles task picks the rule, skill, docs and playbook leaves a
//! message needs read first, and the pick is recorded in the session.

use frank_loader::playbook::PlaybookFile;

use super::*;

impl Chat {
    /// The pre-reply step: the principles task answers, in one batched call, which rule, skill,
    /// docs and playbook leaves `message` needs read first. Returns the `Read before replying:` line for the yes
    /// answers, or `None` when the step is off, names none, or fails. The pick, or the failure, is
    /// recorded in the session. Only the root chat runs it, and only when the run saves a session.
    pub(super) async fn pre_reply(&self, message: &str) -> Option<String> {
        if self.lane.is_some() || self.no_session {
            return None;
        }
        let generation = self.shared.generation();
        let settings = generation.settings();
        let decision = settings
            .get::<frank_settings::decision::DecisionSettings>()
            .clone();
        if !decision.pre_reply {
            return None;
        }
        // A slash command expands by matching the first characters of the message (`templates::expand`
        // and `skills::expand_command`), so a line prepended in front of it would stop the expansion.
        // The step is skipped for such a turn; the command runs exactly as it did before.
        if message.starts_with('/') {
            return None;
        }
        let judge = settings.get::<frank_settings::judge::JudgeSettings>().clone();
        let secrets = settings
            .get::<frank_settings::secrets::SecretsSettings>()
            .clone();
        let search = settings
            .get::<frank_settings::session_search::SessionSearchSettings>()
            .clone();
        let agent_dir = generation.setup.agent_dir.clone();
        let cwd = generation.setup.cwd.clone();
        let stream_event_max_bytes = settings.http_stream_event_max_bytes;
        let mut leaves: Vec<(String, String)> = Vec::new();
        for skill in generation.skills.iter() {
            leaves.push((format!("skill://{}", skill.name), skill.description.clone()));
        }
        let playbooks = Arc::clone(&generation.playbooks);
        let playbook_list = generation
            .skills
            .iter()
            .find(|skill| skill.name == PLAYBOOKS_SKILL)
            .map(|skill| skill.file_path.clone());
        let project_config = generation.setup.project_config();
        let message = message.to_owned();
        // The pre-reply budget is the decision request's own timeout, so the blocking thread always
        // finishes by itself. The join is awaited rather than given a second, shorter timeout:
        // abandoning a `spawn_blocking` handle leaves its thread running with nobody to read it.
        let budget = std::time::Duration::from_secs(decision.pre_reply_timeout_secs);
        let task = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<String>> {
            for rule in load_rules(&agent_dir, project_config.as_deref(), &mut Vec::new()) {
                leaves.push((format!("rule://{}", rule.name), rule.description));
            }
            for path in crate::prompt::doc_paths() {
                leaves.push((
                    format!("docs://{path}"),
                    crate::prompt::doc_summary(path).to_owned(),
                ));
            }
            leaves.extend(playbook_leaves(&playbooks, playbook_list.as_deref()));
            let backend = crate::runtime::open_principles_judge(
                &decision,
                &secrets,
                &search,
                &agent_dir,
                &cwd,
                stream_event_max_bytes,
                budget,
            )?;
            let principles: Vec<frank_decision::tasks::PrincipleLeaf> = leaves
                .iter()
                .map(|(name, description)| frank_decision::tasks::PrincipleLeaf {
                    name,
                    description,
                })
                .collect();
            frank_decision::tasks::principles(
                backend.as_ref(),
                &decision.principles_instructions,
                &message,
                &principles,
                judge.threshold,
            )
        });
        let outcome = task.await.map_err(anyhow::Error::from).and_then(|picked| picked);
        match outcome {
            Ok(uris) => {
                let content = serde_json::json!({ "uris": uris }).to_string();
                self.record_pre_reply(PRE_REPLY_ENTRY, &content);
                (!uris.is_empty())
                    .then(|| format!("{}{}", frank_decision::tasks::PRE_REPLY_LEAD, uris.join(", ")))
            }
            Err(error) => {
                let content = serde_json::json!({ "reason": format!("{error:#}") }).to_string();
                self.record_pre_reply(PRE_REPLY_FAILED_ENTRY, &content);
                None
            }
        }
    }

    fn record_pre_reply(&self, custom_type: &str, content: &str) {
        if let Err(error) = self.session.borrow_mut().append_custom(custom_type, content) {
            self.warnings.borrow_mut().push(format!(
                "frank: warning: could not record the pre-reply step: {error:#}"
            ));
        }
    }
}

/// The skill whose `- **<title>.** <use>` lines say when each playbook fits.
const PLAYBOOKS_SKILL: &str = "playbooks";

/// One leaf per playbook: the `playbooks/<file>.md` address (`frank_decision::tasks::playbook_address`,
/// which `own_text` recognises) the `read` tool resolves through the run's playbooks
/// (`local_addr::playbook_path`), and its title with its one-line use. A file name that has no such
/// address is not offered. `list` is the file of
/// the `playbooks` skill, `None` when the run has no such skill. A playbook whose text cannot be read or
/// has no heading is described by its name.
fn playbook_leaves(playbooks: &[PlaybookFile], list: Option<&Path>) -> Vec<(String, String)> {
    let list = list
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    playbooks
        .iter()
        .filter_map(|playbook| {
            let address = frank_decision::tasks::playbook_address(playbook.name())?;
            let description = std::fs::read_to_string(playbook.path())
                .ok()
                .and_then(|text| frank_loader::frontmatter::parse(&text).ok())
                .and_then(|parsed| frank_loader::playbook::title_and_use(&parsed.body, &list))
                .unwrap_or_else(|| playbook.name().to_owned());
            Some((address, description))
        })
        .collect()
}

/// The customType of the session entry the pre-reply step writes for each turn it picks for; its
/// content is `{"uris": [...]}`, the leaves the principles task said yes to.
const PRE_REPLY_ENTRY: &str = "pre-reply";

/// The customType of the session entry the pre-reply step writes when it fails; its content is
/// `{"reason": "..."}`.
const PRE_REPLY_FAILED_ENTRY: &str = "pre-reply-failed";

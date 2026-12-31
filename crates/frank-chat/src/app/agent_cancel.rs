//! The Agents tab's cancel key. The first press on a running child asks, the second cancels its lane
//! through `Op::LaneCancel`, the op `frank lane cancel` sends, so the child's `task` card, the
//! panel's rosters and `frank lane list` all read it back as cancelled.

use frank_settings::panel::PanelTab;
use frank_panel::tabs::agents::Cancel;
use frank_rpc::client::UnixClient;
use frank_fmt::text::fill;
use frank_runtime::runtime::setup::emit_warning;

use crate::remote::RemoteChat as Chat;
use super::Flow;
use super::panel::paints_rows;
use crate::keymap::Action;

/// What the key does once the row under the cursor is known, with the row's words copied out so
/// the chat state can change while it runs.
enum Step {
    Ask { id: String, lane: String },
    Cancel { id: String, lane: String },
    Report(String),
}

impl super::Ui<'_> {
    /// Answers the cancel key while the Agents tab shows rows, the input is empty and the cursor is
    /// on an agent. `asked` is the lane a pending ask named; `on_key` takes it on every key, so any
    /// other key drops the ask. `typed` is the character a printable press types, which has no key id.
    pub(super) async fn agent_cancel_key(
        &mut self,
        chat: &Chat,
        id: Option<&str>,
        typed: Option<char>,
        asked: Option<String>,
    ) -> Option<Flow> {
        let mut buf = [0u8; 4];
        let typed = typed.map(|c| &*c.encode_utf8(&mut buf));
        let keys = &self.prefs.keys;
        if !(keys.matches(Action::AgentCancel, id) || keys.matches(Action::AgentCancel, typed))
            || !self.state.input.lines().iter().all(String::is_empty)
            || !frank_sidebar::focused()
            || !paints_rows(self.state.sidebar.mode)
            || !self.column_painted()
            || self.column_hidden_by_ask()
            // A lane chat in the split view leaves the keys to its composer unless the
            // Agents tree (the roster) holds them; the tree path is the plain list path.
            || (frank_sidebar::lane_detail::is_open()
                && !frank_sidebar::lane_detail::agents_tree_focused())
            || self.state.sidebar.selected_id() != PanelTab::Agents.id()
            || !self.state.sidebar.agents_native()
        {
            return None;
        }
        let text = &self.app.text_table.tui.agents;
        // The column paints this tab, so the highlighted lane is old Frank's selection, not the HUD cursor.
        let lane = frank_sidebar::selected_agent_lane()?;
        let step = match frank_panel::tabs::agents::cancel_for_lane(self.document.as_ref()?, &lane)?
        {
            Cancel::Lane { id, lane } if asked.as_deref() == Some(lane) => Step::Cancel {
                id: id.to_owned(),
                lane: lane.to_owned(),
            },
            Cancel::Lane { id, lane } => Step::Ask {
                id: id.to_owned(),
                lane: lane.to_owned(),
            },
            Cancel::NoLane { id } => Step::Report(fill(&text.cancel_no_lane, &[("id", id)])),
            Cancel::Settled { id, state } => {
                Step::Report(fill(&text.cancel_settled, &[("id", id), ("state", state)]))
            }
        };
        match step {
            Step::Ask { id, lane } => {
                let key = self.prefs.keys.label(Action::AgentCancel);
                let ask = fill(
                    &text.cancel_confirm,
                    &[("id", &id), ("lane", &lane), ("key", &key)],
                );
                frank_sidebar::set_cancel_ask(Some((lane.clone(), ask)));
                self.cancel_pending = Some(lane);
            }
            Step::Cancel { id, lane } => self.cancel_lane(chat, &id, &lane),
            Step::Report(line) => self.state.push_warning(line),
        }
        Some(Flow::Continue)
    }

    /// Cancels `lane` on the daemon, as `frank lane cancel` does, and reports which way it went
    /// through the chat's warning sink once the task has settled.
    fn cancel_lane(&mut self, chat: &Chat, id: &str, lane: &str) {
        let text = &self.app.text_table.tui.agents;
        let cancelled = text.cancelled.clone();
        let cancel_failed = text.cancel_failed.clone();
        let id = id.to_owned();
        let lane = lane.to_owned();
        let socket = self.daemon.socket();
        let session = chat.session_id();
        tokio::spawn(async move {
            let outcome = match UnixClient::connect(&socket).await {
                Ok(mut client) => client.lane_cancel(&lane, session.as_deref()).await,
                Err(error) => Err(error),
            };
            let line = match outcome {
                Ok(()) => fill(&cancelled, &[("id", &id), ("lane", &lane)]),
                Err(error) => fill(
                    &cancel_failed,
                    &[("id", &id), ("lane", &lane), ("error", &error.to_string())],
                ),
            };
            emit_warning(&line);
        });
    }
}

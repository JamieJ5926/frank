use super::super::remote::RemoteChat as Chat;
use super::super::state::{Overlay, Pick};
use super::trace::start_trace;
use frank_settings::panel::PanelTab;
use frank_rpc::protocol::MirrorParts;

impl super::Ui<'_> {
    /// The transcript views this screen draws: `tree` while the `/tree` browser is up, while a
    /// `/tree` move is pending (its pictures are read from the tree), while the
    /// `/fork` picker is up (the pick reads its message's pictures there), or while the sidebar
    /// is open on a tab that reads it (the column's Usage, Models, Proxy or IRC tab, or v2's Usage
    /// tab), `branch` while `/plan-review` is up, and the base view otherwise. The column's
    /// Agents tab does not read the tree, so the default strip does not carry the transcript a second
    /// time. `/plan-review` reads `branch` when it opens, and `fetch_branch_view` fetches it when a
    /// command runs.
    pub(in crate::app) fn wanted_parts(&self) -> MirrorParts {
        let column = frank_sidebar::active_tab();
        let selected = self.state.sidebar.selected_id();
        let tree_tab = self.state.sidebar.mode.open()
            && (frank_sidebar::column_tree_tab_ids().iter().any(|id| *id == column)
                || selected == PanelTab::Usage.id());
        // The redesign session column draws whenever the design is redesign and the panel is not
        // docked, with its Usage section summing the journal entries, so it needs the tree then.
        let session_column = self.look.redesign
            && self.state.sidebar.mode != frank_tui_chat::chat::panel::PanelMode::Docked;
        let tree_overlay = matches!(
            &self.state.overlay,
            Overlay::Tree { .. } | Overlay::Pick { kind: Pick::Fork, .. }
        );
        if tree_tab || session_column || tree_overlay || self.state.tree_move.is_some() {
            MirrorParts {
                tree: true,
                branch: false,
                fork: false,
            }
        } else if matches!(&self.state.overlay, Overlay::PlanReview(_)) {
            MirrorParts {
                tree: false,
                branch: true,
                fork: false,
            }
        } else {
            MirrorParts::BASE
        }
    }
    /// Asks for exactly the views the screen draws. Growing the request refreshes once, so a view is
    /// there before it is drawn; shrinking only records it, and the next ordinary refresh sends the
    /// smaller request.
    pub(in crate::app) async fn sync_parts(&mut self, chat: &mut Chat) {
        let trace_at = std::time::Instant::now();
        let want = self.wanted_parts();
        let had = chat.parts();
        if had == want {
            return;
        }
        chat.want_parts(want);
        let grew =
            (want.tree && !had.tree) || (want.branch && !had.branch) || (want.fork && !had.fork);
        if grew {
            // The journal snapshots were cached from the view before this grow, so the next publish reads them afresh.
            self.state.panel_window_invalidate();
        }
        if grew && let Err(error) = chat.refresh().await {
            self.state.push_error(format!("{error:#}"));
        }
        start_trace("sync parts work", trace_at);
    }
}

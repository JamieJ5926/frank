//! The `/home` view's glue: opens it over the daemon feed, runs its keys against the daemon, and
//! keeps its rows and the footer's daemon counts current.

use frank_rpc::client::UnixClient;
use frank_runtime::runtime::setup::emit_warning;
use ratatui::crossterm::event::KeyEvent;

use crate::home::{self, HomeAction, HomeView};
use crate::keys::{key_data, key_id};
use crate::remote::RemoteChat as Chat;
use crate::state::footer::home_look_fingerprint;
use crate::state::Overlay;

use super::Flow;

impl super::Ui<'_> {
    /// `/home`: opens the view over the daemon's current feed. With no feed yet there is nothing to list.
    pub(in crate) fn open_home(&mut self, chat: &Chat) {
        let feed = chat.feed();
        match feed.as_deref() {
            Some(doc) => self.state.open_home(HomeView::new(doc, &self.look.footer)),
            None => self.state.push_error("no daemon feed yet".to_owned()),
        }
    }

    /// Re-derives the open view's rows from the feed and the footer's daemon counts. Runs every frame;
    /// with no feed the last counts stand. The footer's activities fold with or without a feed, so
    /// this chat's own background jobs show even before one arrives. The feed-derived rows and
    /// activities are read again only when the feed pointer, the running jobs, the session, the
    /// activity slot, the minute or the footer look changed.
    pub(super) fn refresh_home(&mut self, chat: &Chat) {
        let feed = chat.feed();
        let jobs = chat.running_jobs_for();
        let own = chat.session_id();
        let now = frank_types::now_ms();
        let rotate = self.prefs.activity_rotate_secs;
        let slot = (now / 1000).checked_div(rotate).unwrap_or(0);
        let doc = feed.as_deref();
        let feed_key = doc.map_or(0, |doc| doc as *const _ as usize);
        let look = home_look_fingerprint(&self.look.footer);
        let due = self
            .state
            .home_refresh_due(feed_key, jobs, own.as_deref(), slot, look);
        if due {
            let activities = home::footer_activities(doc, own.as_deref(), jobs, now);
            self.state.set_activities(activities);
        }
        let index = if rotate == 0 || !self.state.has_activities() {
            0
        } else {
            slot as usize
        };
        self.state.set_activity_index(index);
        self.state.set_session(chat.session_name());
        self.state.set_sidebar_session_id(chat.session_id());
        self.state.refresh_usage(self.prefs.usage_refresh);
        let Some(doc) = doc else {
            return;
        };
        let (sessions, lanes) = home::activity(doc, own.as_deref());
        self.state.set_daemon_activity(Some(sessions));
        self.state.set_lanes(lanes);
        if due && let Overlay::Home(view) = &mut self.state.overlay {
            view.refresh(doc, &self.look.footer);
        }
    }

    /// Runs one key of the open `/home` view. Attach and cancel go to the daemon from here; a new
    /// session needs the chat mutably, so it returns to the event loop as `Flow::HomeNew`.
    pub(super) async fn home_key(&mut self, chat: &Chat, key: &KeyEvent) -> Flow {
        let id = key_id(key);
        let typed = key_data(key).and_then(single_char);
        let action = match &mut self.state.overlay {
            Overlay::Home(view) => view.key(id.as_deref(), typed, &self.look.footer),
            _ => return Flow::Continue,
        };
        match action {
            HomeAction::None => Flow::Continue,
            HomeAction::Close => {
                self.state.close_home();
                Flow::Continue
            }
            HomeAction::Attach(session) => {
                self.state.close_home();
                Flow::HomeAttach(session)
            }
            HomeAction::NewSession => {
                self.state.close_home();
                Flow::HomeNew
            }
            HomeAction::Notice(text) => {
                self.state.push_notice(text);
                Flow::Continue
            }
            HomeAction::CancelSession(session) => {
                Self::home_cancel_turn(chat, &session);
                Flow::Continue
            }
            HomeAction::CancelLane(lane) => {
                self.home_cancel_lane(chat, &lane);
                Flow::Continue
            }
        }
    }

    /// Starts the session's cancel beside the loop and reports the outcome through the chat's
    /// warning sink when the daemon answers.
    fn home_cancel_turn(chat: &Chat, session: &str) {
        let chat = Chat::clone(chat);
        let session = session.to_owned();
        tokio::task::spawn_local(async move {
            let line = match chat.cancel_session(&session).await {
                Ok(()) => format!("cancelled session {session}"),
                Err(error) => format!("{error:#}"),
            };
            emit_warning(&line);
        });
    }

    fn home_cancel_lane(&mut self, chat: &Chat, lane: &str) {
        let session = chat.session_id();
        let socket = self.daemon.socket();
        let lane = lane.to_owned();
        tokio::spawn(async move {
            let outcome = match UnixClient::connect(&socket).await {
                Ok(mut client) => client.lane_cancel(&lane, session.as_deref()).await,
                Err(error) => Err(error),
            };
            match outcome {
                Ok(()) => emit_warning(&format!("cancelled lane {lane}")),
                Err(error) => emit_warning(&format!("{error:#}")),
            }
        });
    }
}

/// The typed text when it is exactly one character, which is what the view's filter takes.
fn single_char(text: String) -> Option<char> {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

use super::super::commands::changelog;
use super::super::refresh;
use super::super::remote::RemoteChat as Chat;
use anyhow::Result;
use frank_theme::chat_theme;
use frank_tui::terminal::leave_terminal;
use frank_types::BuildId;
use frank_fmt::text::fill;
use std::env;
use std::path::{Path, PathBuf};
use tokio::task::{JoinError, JoinHandle};

/// Why a pending restart waits: the user asked for it, or the watch saw a new build of the binary.
pub(in crate::app) enum Cause {
    Asked,
    /// The watch saw another build of the binary.
    Build,
}
/// Whether a pending restart can advance now. Daemon-owned background jobs survive the chat
/// process exec and deliver their results when the resumed chat reconnects, so only chat-local
/// state (an open picker, a running report task, or queued/held commands) holds the restart.
pub(in crate::app) fn restart_ready(
    pending: bool,
    picking: bool,
    info_task_running: bool,
    held_empty: bool,
    waiting_empty: bool,
) -> bool {
    pending && !picking && !info_task_running && held_empty && waiting_empty
}
/// The notice a resumed chat shows after a refresh: the build it resumed on and what the snapshot
/// carried over.
pub(in crate::app) fn resumed_notice(
    build: BuildId,
    snapshot: &refresh::Snapshot,
    texts: &chat_theme::Look,
) -> String {
    let mut kept = Vec::new();
    if !snapshot.draft.text().is_empty() {
        kept.push(texts.resumed_kept_draft.clone());
    }
    if !snapshot.follow && snapshot.scroll > 0 {
        kept.push(fill(
            &texts.resumed_kept_scroll,
            &[("row", snapshot.scroll.to_string().as_str())],
        ));
    }
    match snapshot.follow_ups.len() + snapshot.steers.len() {
        0 => {}
        1 => kept.push(texts.resumed_kept_queued_one.clone()),
        n => kept.push(fill(
            &texts.resumed_kept_queued_many,
            &[("count", n.to_string().as_str())],
        )),
    }
    let head = fill(
        &texts.resumed_status,
        &[("version", build.version), ("sha", build.sha)],
    );
    if kept.is_empty() {
        head
    } else {
        format!("{head}: {}", kept.join(", "))
    }
}
/// Resolves when the probe's blocking task ends, with the reason it ran. With no probe running it
/// resolves to `None`, which disables its select branch.
pub(in crate::app) async fn probe_done(
    probe: &mut Option<Probe>,
) -> Option<(Why, Result<ProbeResult, JoinError>)> {
    match probe {
        Some(Probe::Running { why, task }) => Some((*why, task.await)),
        _ => None,
    }
}
/// Why a probe runs: a /restart asked for it, or the watch saw the installed binary change.
#[derive(Clone, Copy)]
pub(in crate::app) enum Why {
    Restart,
    Watch,
}
/// The exe a probe ran on, and its `--version` line or the reason it failed.
pub(in crate::app) type ProbeResult = (PathBuf, Result<String, String>);
/// A probe of the installed binary.
pub(in crate::app) enum Probe {
    /// Runs on a blocking thread, which may take a few seconds; the loop awaits it with the keys.
    Running {
        why: Why,
        task: JoinHandle<ProbeResult>,
    },
    /// The binary passed; the exec waits until the running background jobs are done.
    Passed(PathBuf),
}

impl super::Ui<'_> {
    /// Asks for a restart. The loop's next pass probes the binary and execs once no chat-local
    /// blocker (an open picker, a running report task, or queued/held commands) is active.
    /// Daemon-owned background jobs survive the exec, so the restart does not wait for them.
    /// The draft and queues travel in the snapshot, so typed text is kept and the restart does
    /// not wait for the input to be empty. A passed probe is dropped: it read the binary before
    /// this request, and the exec must run a probe this request started.
    pub(in crate) fn request_restart(&mut self) {
        if matches!(self.probe, Some(Probe::Passed(_))) {
            self.probe = None;
        }
        self.restart = true;
        self.cause = Cause::Asked;
    }
    /// Advances a pending restart: starts the probe the first time, and execs once the probe has
    /// passed.
    pub(in crate::app) async fn advance_restart(&mut self, chat: &Chat) -> Result<()> {
        match self.probe.take() {
            None => self.start_probe(),
            Some(running @ Probe::Running { .. }) => self.probe = Some(running),
            Some(Probe::Passed(exe)) => {
                if matches!(self.cause, Cause::Build) && self.watched_build_moved() {
                    return Ok(());
                }
                return self.exec_self(chat, &exe).await;
            }
        }
        Ok(())
    }
    /// Drops a watched swap when the file changed after its probe read it. The newer file is watched
    /// afresh and probed on a later pass. `false` when the file is still the one that passed.
    pub(in crate::app) fn watched_build_moved(&mut self) -> bool {
        let Some(watch) = self.watch.as_mut() else {
            return false;
        };
        if watch.unchanged() {
            return false;
        }
        self.restart = false;
        self.cause = Cause::Asked;
        let text = self.state.texts().restart_build_changed_again.clone();
        self.state.push_row_notice(text);
        true
    }
    /// Starts the probe of the binary this chat started from, for a /restart.
    pub(in crate::app) fn start_probe(&mut self) {
        match self.binary.clone() {
            Ok(exe) => self.spawn_probe(Why::Restart, exe),
            Err(error) => self.fail_restart(format!("restart: {error}")),
        }
    }
    /// Runs `refresh::probe_version` on a blocking thread, which may take a few seconds, so the
    /// loop keeps drawing and reading keys while it runs.
    pub(in crate::app) fn spawn_probe(&mut self, why: Why, exe: PathBuf) {
        let task = tokio::task::spawn_blocking(move || {
            let result = refresh::probe_version(&exe);
            (exe, result)
        });
        self.probe = Some(Probe::Running { why, task });
    }
    /// Replaces this process with `exe`, resuming the chat's session (its file, or the id of an
    /// unsaved chat the daemon holds) on the model and level it runs now. A saved chat's state
    /// (draft, scroll, queues, a running `/loop`) is written to the snapshot file first, and the replacement restores
    /// it. The side panel is dropped and the chat closed first, so no
    /// listener or MCP server outlives the exec. The exec skips the `Restore` guard, so the
    /// terminal is restored here.
    pub(in crate::app) async fn exec_self(&mut self, chat: &Chat, exe: &Path) -> Result<()> {
        let file = chat.session_file();
        let session = match &file {
            Some(file) => file.clone(),
            // An unsaved (`--no-session`) chat outside the daemon has its history only in this
            // process, so the exec would drop it.
            None if chat.is_outside() => {
                self.fail_restart(
                    "restart: this unsaved chat lives only in this process (chat.placement = \"outside\"), so it keeps running on this build".to_owned(),
                );
                return Ok(());
            }
            // The daemon holds an unsaved chat, and the replacement attaches to it by id. Attach
            // first: a daemon that was restarted no longer has it, and the replacement would exit.
            None => {
                // The replacement restores a snapshot by session file, so typed and queued text
                // of an unsaved chat would be lost.
                if !self.state.input.expanded().is_empty()
                    || !self.state.follow_up.is_empty()
                    || !self.state.steering.is_empty()
                {
                    self.fail_restart(
                        "restart: this unsaved chat cannot carry typed or queued text over, so send or clear it, then /restart".to_owned(),
                    );
                    return Ok(());
                }
                // A running /loop is carried by the snapshot too, so it would end without a word.
                if self.active_loop.is_some() {
                    self.fail_restart(
                        "restart: this unsaved chat cannot carry a running /loop over, so /loop stop it, then /restart".to_owned(),
                    );
                    return Ok(());
                }
                let Some(id) = chat.session_id() else {
                    self.fail_restart("restart: this chat has no session to resume".to_owned());
                    return Ok(());
                };
                if let Err(error) = chat.reattach(&id).await {
                    self.fail_restart(format!("restart: cannot rejoin this unsaved chat: {error:#}"));
                    return Ok(());
                }
                PathBuf::from(id)
            }
        };
        if let Some(file) = &file {
            let Some(key) = refresh::snapshot_key(file) else {
                self.fail_restart("restart: this chat has no session file to resume".to_owned());
                return Ok(());
            };
            let changelog_shas = changelog::entry_shas();
            let snapshot = refresh::Snapshot {
                build_sha: self.build.sha.to_owned(),
                changelog_sha: changelog_shas.first().cloned(),
                changelog_shas,
                session: chat.session_id().unwrap_or_default(),
                follow_ups: Vec::new(),
                steers: Vec::new(),
                draft: Default::default(),
                follow: self.state.scroll.is_following(),
                scroll: u32::try_from(self.state.scroll.offset()).unwrap_or(u32::MAX),
                saved_at_ms: frank_types::now_ms(),
                panel: Some(self.panel_snapshot()),
                active_loop: self
                    .active_loop
                    .as_ref()
                    .map(|active| active.save(std::time::Instant::now(), frank_types::now_ms())),
            };
            if let Err(reason) =
                refresh::write_chat_snapshot(&mut self.state, &self.snapshot_dir, &key, snapshot)
            {
                self.fail_restart(format!("restart: {reason}"));
                return Ok(());
            }
        }
        // A chain restart passes no `--model`, so the replacement starts on the chain and keeps
        // its failover. A `--model` would pin the row the chat is on now.
        let model = format!("{}/{}", chat.provider(), chat.model_id());
        let resume = refresh::Resume {
            session: &session,
            model: if chat.chain().is_some() {
                None
            } else {
                Some(&model)
            },
            thinking: chat.thinking().1.name(),
            plan: chat.plan_on(),
            advisor: chat.advisor_on(),
        };
        let argv = refresh::exec_argv(env::args_os().skip(1), &resume);
        chat.close().await;
        // The surface closes before the exec, which runs no destructor.
        let _ = super::startup::close_native_surface();
        leave_terminal();
        // Written before the exec, which does not return on success and runs no destructor.
        let _ = frank_machine::process_log::write_line(&format!(
            "frank pid {}: exiting: reload onto {}",
            std::process::id(),
            exe.display()
        ));
        // An in-process turn loop's job journals and queued file removals do not survive the exec.
        frank_tools::jobs::flush_journals();
        let error = refresh::exec_replacement(exe, &argv);
        Err(anyhow::anyhow!(
            "restart: exec {} failed: {error}",
            exe.display()
        ))
    }
    /// Ends a pending restart with `notice` as an error row. The chat keeps running.
    pub(in crate::app) fn fail_restart(&mut self, notice: String) {
        self.state.push_error(notice);
        self.restart = false;
        self.cause = Cause::Asked;
        self.drop_probe();
    }
    /// Cancels a pending restart on the interrupt key.
    pub(in crate::app) fn cancel_restart(&mut self) {
        self.restart = false;
        self.cause = Cause::Asked;
        self.drop_probe();
        let text = self.state.texts().restart_cancelled.clone();
        self.state.push_notice(text);
    }
    /// Drops the probe without its result. A watch probe's pending fingerprint is read again, so
    /// the watch keeps seeing the file.
    pub(in crate::app) fn drop_probe(&mut self) {
        let watching = matches!(
            self.probe.take(),
            Some(Probe::Running {
                why: Why::Watch,
                ..
            })
        );
        if let Some(watch) = self.watch.as_mut().filter(|_| watching) {
            watch.retry();
        }
    }
    /// Polls the watched binary. A changed file starts its probe, and `probe_finished` applies the
    /// result.
    pub(in crate::app) fn check_watch(&mut self) {
        let Some(watch) = self.watch.as_mut() else {
            return;
        };
        if watch.observe().is_none() {
            return;
        }
        let exe = watch.exe().to_path_buf();
        self.spawn_probe(Why::Watch, exe);
    }
    /// Applies a finished probe. A /restart passes or fails. A watch probe accepts the file it read:
    /// a build with this build's sha needs nothing more, another build restarts the chat once the
    /// gate clears, and a build that cannot run is accepted too, so it is reported once.
    pub(in crate::app) fn probe_finished(
        &mut self,
        why: Why,
        joined: Result<ProbeResult, JoinError>,
    ) {
        match (why, joined) {
            (Why::Restart, Ok((exe, Ok(_)))) => self.probe = Some(Probe::Passed(exe)),
            (Why::Restart, Ok((_, Err(reason)))) => self.fail_restart(format!("restart: {reason}")),
            (Why::Restart, Err(error)) => self.fail_restart(format!("restart: {error}")),
            (Why::Watch, Ok((exe, Ok(line)))) => {
                if let Some(watch) = self.watch.as_mut() {
                    watch.accept();
                }
                self.probe = None;
                // A version line with no sha cannot be told apart from this build, so it never
                // restarts the chat: otherwise every restart into it would read as another build.
                if refresh::version_sha(&line).is_some_and(|sha| sha != self.build.sha) {
                    self.cause = Cause::Build;
                    self.restart = true;
                    self.probe = Some(Probe::Passed(exe));
                }
            }
            (Why::Watch, Ok((_, Err(reason)))) => self.watch_cannot_run(reason),
            (Why::Watch, Err(error)) => self.watch_cannot_run(error.to_string()),
        }
    }
    /// Accepts a watched build that cannot run and says why. The next change to the file is read.
    pub(in crate::app) fn watch_cannot_run(&mut self, reason: String) {
        self.probe = None;
        if let Some(watch) = self.watch.as_mut() {
            watch.accept();
        }
        let text = fill(
            &self.state.texts().restart_cannot_run,
            &[("reason", &reason)],
        );
        self.state.push_row_notice(text);
    }
}

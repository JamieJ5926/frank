use crate::remote::RemoteChat as Chat;
use super::wake::{Next, Prompt};
use anyhow::Result;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;

impl super::Ui<'_> {
    /// Enter on `/plan-review`: leaves plan mode and runs the plan as a turn, through the same path
    /// a typed message takes.
    pub(in crate::app) async fn execute_plan(
        &mut self,
        chat: &mut Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        let texts = match frank_runtime::runtime::setup::Setup::load(chat.trust_override())
            .and_then(|setup| {
                frank_runtime::prompt::PromptTexts::load(self.agent_dir, setup.seed())
            }) {
            Ok(texts) => texts,
            Err(error) => {
                self.state.push_error(format!("{error:#}"));
                return Ok(Next::Idle);
            }
        };
        if let Err(error) = chat.set_plan(false).await {
            self.state.push_error(format!("{error:#}"));
            return Ok(Next::Idle);
        }
        self.sync_model_view(chat);
        let prompt = frank_runtime::plan::execute_prompt(&texts)
            .trim_end()
            .to_owned();
        self.state.push_harness_user(&prompt);
        self.turn(
            chat,
            Prompt::Text(prompt, Vec::new(), frank_types::hook::PromptSource::Plan),
            keys,
        )
        .await
    }
    /// The rows `/plan-review` draws at `width`: the plan captured when it opened, drawn as the
    /// transcript draws a reply, else the empty-plan text.
    pub(in crate::app) fn plan_rows(
        plan: Option<&str>,
        empty: &str,
        look: &frank_tui_chat::chat::Look,
        width: u16,
    ) -> Vec<ratatui::text::Line<'static>> {
        match plan {
            Some(text) if !text.trim().is_empty() => {
                frank_tui_chat::chat::transcript::reply_lines(text, look, width)
            }
            _ => vec![ratatui::text::Line::raw(empty.to_owned())],
        }
    }
}

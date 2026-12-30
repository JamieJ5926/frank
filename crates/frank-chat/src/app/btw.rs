use super::super::remote::RemoteChat as Chat;

impl super::Ui<'_> {
    /// Starts an `/issue` side question: the daemon's side question, as an issue card. Its end
    /// arrives on the side-question channel the loop selects on.
    pub(in crate) async fn start_issue(&mut self, chat: &Chat, question: &str) {
        self.open_side_card(chat, question).await;
    }

    async fn open_side_card(&mut self, chat: &Chat, question: &str) {
        if question.trim().is_empty() {
            self.state.push_error("Usage: /issue <question>".to_owned());
            return;
        }
        match chat.btw_start(question).await {
            Ok(sid) => {
                self.state.start_issue(question);
                self.state.side.id = Some(sid);
            }
            Err(error) => self.state.push_error(format!("{error:#}")),
        }
    }
    /// Ends the running side question and closes its card, leaving the turn beside it alone.
    pub(in crate::app) async fn cancel_btw(&mut self, chat: &Chat) {
        if self.state.btw_running()
            && let Err(error) = chat.btw_cancel().await
        {
            self.state.push_error(format!("{error:#}"));
        }
        self.state.close_btw();
    }
}

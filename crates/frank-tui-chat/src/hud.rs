//! The HUD's view structs: the shape of the panel wire's inbox and mail values that the chat
//! widgets read. They live here so this crate does not depend on the panel wire crate. The UI
//! wiring converts each wire value into these, field by field.

/// The decision inbox as the HUD strip and the Inbox tab show it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InboxView {
    /// Open items, in the order the daemon sends them.
    pub items: Vec<InboxLine>,
}

/// One open inbox item, with the fields the HUD draws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxLine {
    /// The item's id, which a digit key answers it by.
    pub id: String,
    /// `decision`, `question`, `demo`, `report` or `setting`.
    pub kind: String,
    pub title: String,
    pub urgent: bool,
    /// Option labels in order; the digit keys pick by position.
    pub options: Vec<String>,
    /// The option taken at the deadline.
    pub default_option: Option<String>,
}

impl InboxLine {
    /// An open item the user can answer. A report never is; a question takes free text; any other kind
    /// (decision, setting, demo) needs options.
    pub fn answerable(&self) -> bool {
        self.kind != "report" && (!self.options.is_empty() || self.kind == "question")
    }
}

/// The mail section. The chat draws none of its fields, so the view carries none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailView {}

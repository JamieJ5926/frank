//! Held attachments above the chat input: large pastes and images.
//!
//! The band draws one dim row per attachment directly above the input box.
//! Held items are never inserted as text; the send path takes them whole.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageContent {
    pub mime: String,
    pub base64: String,
}

/// One held attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attachment {
    Image(ImageContent),
    Paste(String),
}

/// Attachments held for the next submitted message, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pending {
    items: Vec<Attachment>,
}

impl Pending {
    /// Drops the newest attachment; `false` when none was held.
    pub fn pop(&mut self) -> bool {
        self.items.pop().is_some()
    }

    /// True when no attachment is held.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    /// True when an image is held.
    pub fn has_image(&self) -> bool {
        self.items
            .iter()
            .any(|item| matches!(item, Attachment::Image(_)))
    }

    /// Appends every attachment from `other`, keeping its order after ours.
    pub fn append(&mut self, other: Pending) {
        self.items.extend(other.items);
    }

    /// Rows the band needs: one per attachment, zero when empty.
    pub fn band_height(&self) -> u16 {
        u16::try_from(self.items.len()).unwrap_or(u16::MAX)
    }
}

//! Where plain arrow keys go (Enter follows only with panel focus). One cell, not a second focus flag.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrowTarget {
    Chat,
    Panel,
}

impl ArrowTarget {
    pub fn toggle(self) -> Self {
        match self {
            Self::Chat => Self::Panel,
            Self::Panel => Self::Chat,
        }
    }

    pub fn status(self) -> &'static str {
        match self {
            Self::Chat => "arrows: chat",
            Self::Panel => "arrows: panel",
        }
    }
}

//! The fifteen settings the `/settings` Basic tab lists, in the order it lists them, with the words
//! it shows for each. Every `id` is a registry key; `name` is its plain label and `says` what it
//! does, in one line.

/// One Basic setting.
pub(crate) struct Basic {
    pub(crate) id: &'static str,
    pub(crate) name: &'static str,
    pub(crate) says: &'static str,
}

/// The Basic tab's settings, in screen order.
pub(crate) const BASIC: [Basic; 15] = [
    Basic {
        id: "defaultModel",
        name: "Model",
        says: "The model that answers when you start a new chat.",
    },
    Basic {
        id: "defaultProvider",
        name: "Provider",
        says: "Whose account to use when more than one offers the model.",
    },
    Basic {
        id: "defaultThinkingLevel",
        name: "Thinking level",
        says: "How long the model thinks first. Higher is slower and costs more.",
    },
    Basic {
        id: "theme",
        name: "Theme",
        says: "The colours and look of the chat.",
    },
    Basic {
        id: "chat.lightTheme",
        name: "Light theme",
        says: "The look used when the theme is auto and your terminal is light.",
    },
    Basic {
        id: "tools.approvalMode",
        name: "Ask before running",
        says: "When Frank stops to ask before it runs or changes something.",
    },
    Basic {
        id: "sandbox.mode",
        name: "Sandbox",
        says: "Keeps commands from writing outside your project.",
    },
    Basic {
        id: "sandbox.writeRoots",
        name: "Folders it may write",
        says: "Extra folders Frank may change, besides your project.",
    },
    Basic {
        id: "tools.readRoots",
        name: "Folders it may read",
        says: "Extra folders Frank may open, besides your project.",
    },
    Basic {
        id: "defaultProjectTrust",
        name: "Project trust",
        says: "Whether to use a project's own settings the first time you open it.",
    },
    Basic {
        id: "enabledModels",
        name: "Models in the picker",
        says: "The models /model lists. Empty lists them all.",
    },
    Basic {
        id: "chat.busyEnter",
        name: "Message while busy",
        says: "What a message does while Frank works: steer it now, or wait its turn.",
    },
    Basic {
        id: "chat.tuiMode",
        name: "Full screen",
        says: "Whether the chat fills the terminal or scrolls with it.",
    },
    Basic {
        id: "chat.hideThinkingBlock",
        name: "Hide thinking",
        says: "Whether the model's thinking is left out of the chat.",
    },
    Basic {
        id: "panel.dockCols",
        name: "Panel size",
        says: "The widest the side panel may grow, in columns.",
    },
];

use super::PanelTab;

impl PanelTab {
    pub const COUNT: usize = 14;
    pub const ALL: [Self; 14] = [
        Self::Todos,
        Self::Devices,
        Self::Lanes,
        Self::Sessions,
        Self::Queue,
        Self::Usage,
        Self::Models,
        Self::Settings,
        Self::Hooks,
        Self::Extensions,
        Self::Providers,
        Self::Agents,
        Self::Inbox,
        Self::Rules,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Todos => "todos",
            Self::Devices => "devices",
            Self::Lanes => "lanes",
            Self::Sessions => "sessions",
            Self::Queue => "queue",
            Self::Usage => "usage",
            Self::Models => "models",
            Self::Settings => "settings",
            Self::Hooks => "hooks",
            Self::Extensions => "extensions",
            Self::Providers => "providers",
            Self::Agents => "agents",
            Self::Inbox => "inbox",
            Self::Rules => "rules",
        }
    }
}

use super::*;

/// One animation surface: the preset it plays, the part of its entry it paints, whether it
/// loops, and (on `startup` only) the wordmark lettering. `preset` names a built-in or a row of
/// `fxPresets`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FxSlotSettings {
    pub preset: String,
    pub part: String,
    #[serde(rename = "loop")]
    pub r#loop: bool,
    #[serde(default)]
    pub wordmark: Option<String>,
}

/// The animation table. Each field is one surface, keyed `fx.<surface>.<field>`. `panel.motion`
/// is the master switch over all of them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FxSettings {
    pub startup: FxSlotSettings,
    pub new_message: FxSlotSettings,
    pub tool_done: FxSlotSettings,
    pub tool_failed: FxSlotSettings,
    pub tool_running: FxSlotSettings,
    pub panel_open: FxSlotSettings,
    pub panel_close: FxSlotSettings,
    pub popup_open: FxSlotSettings,
    pub ask_picker: FxSlotSettings,
    pub error: FxSlotSettings,
    pub compaction: FxSlotSettings,
    pub child_finished: FxSlotSettings,
    pub tab_switch: FxSlotSettings,
    pub footer_activity: FxSlotSettings,
    pub topbar_usage: FxSlotSettings,
    pub compacting: FxSlotSettings,
    pub new_row: FxSlotSettings,
}

impl FxSettings {
    /// Every surface's name and entry, in registry order.
    pub fn entries(&self) -> [(&'static str, &FxSlotSettings); 17] {
        [
            ("startup", &self.startup),
            ("newMessage", &self.new_message),
            ("toolDone", &self.tool_done),
            ("toolFailed", &self.tool_failed),
            ("toolRunning", &self.tool_running),
            ("panelOpen", &self.panel_open),
            ("panelClose", &self.panel_close),
            ("popupOpen", &self.popup_open),
            ("askPicker", &self.ask_picker),
            ("error", &self.error),
            ("compaction", &self.compaction),
            ("childFinished", &self.child_finished),
            ("tabSwitch", &self.tab_switch),
            ("footerActivity", &self.footer_activity),
            ("topbarUsage", &self.topbar_usage),
            ("compacting", &self.compacting),
            ("newRow", &self.new_row),
        ]
    }
}

/// One user preset: the effect it plays, how long it runs, and its easing curve. The
/// `fxPresets.<name>` table holds one of these.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FxPresetSettings {
    pub effect: String,
    pub duration_ms: u64,
    pub easing: String,
}

/// The `fxPresets` table: each key is a preset name, each value its [`FxPresetSettings`]. A name
/// a surface's `preset` names here replaces the built-in of that name.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct FxPresetsSettings {
    #[serde(flatten)]
    presets: BTreeMap<String, FxPresetSettings>,
}

impl FxPresetsSettings {
    /// A preset's effect, duration in milliseconds and easing: the user row of that name, else the
    /// built-in one. `None` when neither names it.
    pub fn get(&self, name: &str) -> Option<(&str, u64, &str)> {
        match self.presets.get(name) {
            Some(preset) => Some((&preset.effect, preset.duration_ms, &preset.easing)),
            None => BUILTIN_PRESETS
                .iter()
                .find(|(id, ..)| *id == name)
                .map(|&(_, effect, ms, easing)| (effect, ms, easing)),
        }
    }
}

/// The built-in presets: name, effect, duration in milliseconds, easing. A surface names one in
/// its `preset`, unless `fxPresets` holds a row of the same name.
pub const BUILTIN_PRESETS: &[(&str, &str, u64, &str)] = &[
    ("none", "none", 800, "linear"),
    ("bloom900", "bloom", 900, "sineOut"),
    ("coalesce900", "coalesce", 900, "sineOut"),
    ("ignition900", "ignition", 900, "quadOut"),
    ("scanline800", "scanline", 800, "linear"),
    ("bootscan900", "bootscan", 900, "quadOut"),
    ("glowsweep600", "glowsweep", 600, "quadOut"),
    ("drop720", "drop", 720, "cubicOut"),
    ("typewriter880", "typewriter", 880, "quartOut"),
    ("morph880", "morph", 880, "linear"),
    ("hairline800", "hairline", 800, "linear"),
    ("fade120", "fade", 120, "linear"),
    ("fade200", "fade", 200, "quadOut"),
    ("fade250", "fade", 250, "sineOut"),
    ("fade300", "fade", 300, "quadOut"),
    ("fade400", "fade", 400, "quadOut"),
    ("pulse300", "pulse", 300, "quadOut"),
    ("sweepIn150", "sweepIn", 150, "quadOut"),
    ("sweepIn300", "sweepIn", 300, "quadOut"),
    ("fadeIn100", "fadeIn", 100, "quadOut"),
    ("slide", "pingPongSlide", 600, "sineInOut"),
];

/// Effect names an `fxPresets.<name>.effect` may take. The animation engine maps each to its effect.
pub const EFFECT_NAMES: &[&str] = &[
    "none",
    "fade",
    "fadeIn",
    "flash",
    "darken",
    "saturate",
    "hslShift",
    "sweepIn",
    "sweepOut",
    "pulse",
    "dissolve",
    "coalesce",
    "slideIn",
    "slideOut",
    "evolve",
    "bloom",
    "ignition",
    "ripple",
    "storm",
    "bootscan",
    "pingPongSlide",
    "scanline",
    "glowsweep",
    "drop",
    "typewriter",
    "morph",
    "hairline",
];

/// Effects that run until stopped. `frank_tui::fx::FxEffect::loops` is the runtime source; the
/// frank-tui test `looping_effects_match_the_settings_list` keeps this list equal to it.
pub const LOOPING_EFFECTS: &[&str] = &["hslShift", "pingPongSlide"];

/// Easing names an `fxPresets.<name>.easing` may take.
pub const EASING_NAMES: &[&str] = &[
    "linear",
    "sineIn",
    "sineOut",
    "sineInOut",
    "quadIn",
    "quadOut",
    "quadInOut",
    "cubicIn",
    "cubicOut",
    "cubicInOut",
    "quartIn",
    "quartOut",
    "quartInOut",
    "quintIn",
    "quintOut",
    "quintInOut",
    "expoIn",
    "expoOut",
    "expoInOut",
    "circIn",
    "circOut",
    "circInOut",
    "backIn",
    "backOut",
    "backInOut",
    "bounceIn",
    "bounceOut",
    "bounceInOut",
    "elasticIn",
    "elasticOut",
    "elasticInOut",
    "smoothStep",
    "spring",
];

/// Part names an `fx.<surface>.part` may take: the whole entry, its first row, or the rows under it.
pub const PART_NAMES: &[&str] = &["whole", "header", "body"];

/// The keys one `fxPresets` row holds. A row name is any preset name, so the registry names only
/// the built-in rows; `settings.rs` lists these keys for every row of `fxPresets`.
pub const PRESET_FIELDS: &[&str] = &["effect", "durationMs", "easing"];

const PART_DOC: &str = "Which rows of the anchored entry the effect paints: `whole` paints every row of it, `header` only its first row, `body` every row after the first. The panel, popup and tab surfaces ignore `part`.";
const LOOP_DOC: &str = "Replays the effect each time it ends while the surface's moment lasts. Only `toolRunning` and `compacting` have a moment that ends (when no tool card is pending any more, and when the compaction ends); `loop = true` on any other surface is a settings error, because nothing stops it and the frame clock would never idle. An effect that already loops (`hslShift`) does not double up. `panel.motion` off still plays nothing.";
const LOOP_RUNNING_DOC: &str = "Replays the effect each time it ends while the surface's moment lasts: the tool runs (`toolRunning`, the moment ends when no tool card is pending any more) or the compaction runs (`compacting`, the moment ends when the compaction ends). These are the only surfaces `loop = true` is valid on. An effect that already loops (`hslShift`) does not double up. `panel.motion` off still plays nothing.";

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "fx.startup.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.startup.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.newMessage.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "fade250",
        doc: "The preset the input border plays after a message is sent. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.newMessage.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.newMessage.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.toolDone.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "fade200",
        doc: "The preset a tool card plays when its tool finishes. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.toolDone.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "header",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.toolDone.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.toolFailed.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "pulse300",
        doc: "The preset a tool card plays when its tool fails. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.toolFailed.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "header",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.toolFailed.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.toolRunning.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "none",
        doc: "The preset every pending tool card plays while its tool runs, each card its own loop, not only the newest. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.toolRunning.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "header",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.toolRunning.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_RUNNING_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.panelOpen.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "sweepIn150",
        doc: "The preset the side panel plays when it opens, and when its mode changes between the HUD, the dock and the popup (Ctrl-B, `/panel <word>`). `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.panelOpen.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.panelOpen.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.panelClose.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "sweepIn150",
        doc: "The preset played over the cells the side panel vacated when it closes, which show the chat again, so a revealing preset (its effect is `sweepIn`, `fadeIn` or `bloom`) suits it. A fading effect such as `sweepOut` hides those cells until it ends. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.panelClose.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.panelClose.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.popupOpen.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "fadeIn100",
        doc: "The preset a popup plays when it opens. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.popupOpen.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.popupOpen.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.askPicker.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "fadeIn100",
        doc: "The preset the ask picker plays when it opens. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.askPicker.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.askPicker.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.error.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "fade400",
        doc: "The preset an error line plays when it appears. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.error.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.error.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.compaction.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "sweepIn300",
        doc: "The preset the transcript plays when a compaction finishes. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.compaction.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.compaction.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.childFinished.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "fade300",
        doc: "The preset an agent row plays when its child finishes. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.childFinished.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.childFinished.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.tabSwitch.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "fade120",
        doc: "The preset the side panel's tab strip plays when the selected tab changes. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.tabSwitch.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.tabSwitch.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.footerActivity.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "sweepIn300",
        doc: "The preset the footer's activity slot plays when the activity it shows changes. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.footerActivity.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.footerActivity.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.topbarUsage.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "sweepIn300",
        doc: "The preset the top bar's usage bar plays on its cells when that window's percent changes. `none` plays nothing. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.topbarUsage.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: PART_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.topbarUsage.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.compacting.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "none",
        doc: "The preset the status row plays while a compaction runs. A looping preset (`slide`) repeats until the compaction ends; a finite preset plays once unless `fx.compacting.loop` is true. `none` plays nothing. A looping effect (`hslShift` or `pingPongSlide`, so the built-in `slide`) is a settings error in `fx.<surface>.preset` on any surface except `toolRunning` and `compacting`. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.compacting.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: "Ignored on this surface: the status row keeps its place. `whole`, `header` and `body` are the values `part` takes on every surface.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.compacting.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: LOOP_RUNNING_DOC,
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.newRow.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "fade250",
        doc: "The preset the side panel's new row plays when a row first appears. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error. No row fires it until the Agents row builder does, so it plays nothing yet.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.newRow.part",
        category: Category::Appearance,
        ty: SettingTy::Enum(PART_NAMES),
        default: "whole",
        doc: "Which rows of a transcript entry the effect paints. Only transcript-entry surfaces read it, so `newRow` ignores this key. `whole`, `header` and `body` are the values `part` takes on every surface.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.newRow.loop",
        category: Category::Appearance,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Replays the effect each time it ends. Only `toolRunning` and `compacting` may set this true, so `newRow` plays once.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.none.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "none",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.none.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "800",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.none.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "linear",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.bloom900.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "bloom",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.bloom900.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "900",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.bloom900.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "sineOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade120.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "fade",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade120.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "120",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade120.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "linear",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade200.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "fade",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade200.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "200",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade200.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "quadOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade250.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "fade",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade250.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "250",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade250.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "sineOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade300.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "fade",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade300.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "300",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade300.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "quadOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade400.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "fade",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade400.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "400",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fade400.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "quadOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.pulse300.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "pulse",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.pulse300.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "300",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.pulse300.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "quadOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.sweepIn150.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "sweepIn",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.sweepIn150.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "150",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.sweepIn150.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "quadOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.sweepIn300.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "sweepIn",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.sweepIn300.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "300",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.sweepIn300.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "quadOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fadeIn100.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "fadeIn",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fadeIn100.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "100",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.fadeIn100.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "quadOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.slide.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "pingPongSlide",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.slide.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "600",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.slide.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "sineInOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.coalesce900.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "coalesce",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.coalesce900.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "900",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.coalesce900.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "sineOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.ignition900.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "ignition",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.ignition900.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "900",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.ignition900.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "quadOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.scanline800.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "scanline",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.scanline800.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "800",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.scanline800.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "linear",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.bootscan900.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "bootscan",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.bootscan900.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "900",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.bootscan900.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "quadOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    if let Some(rest) = id.strip_prefix("fxPresets.") {
        let (name, field) = rest.rsplit_once('.')?;
        let (effect, duration_ms, easing) = settings.get::<FxPresetsSettings>().get(name)?;
        return Some(match field {
            "effect" => effect.to_owned(),
            "durationMs" => duration_ms.to_string(),
            "easing" => easing.to_owned(),
            _ => return None,
        });
    }
    let (surface, field) = id.strip_prefix("fx.")?.rsplit_once('.')?;
    let (_, entry) = settings
        .get::<FxSettings>()
        .entries()
        .into_iter()
        .find(|(name, _)| *name == surface)?;
    Some(match field {
        "preset" => entry.preset.clone(),
        "part" => entry.part.clone(),
        "loop" => entry.r#loop.to_string(),
        "wordmark" if surface == "startup" => crate::fx_startup::wordmark_value(entry),
        _ => return None,
    })
}

/// Checks one layer's `fx` and `fxPresets` rows that the registry's enum and count checks do not
/// reach: a preset row's effect, easing and duration must be valid, `loop = true` is only
/// meaningful on `toolRunning` and `compacting`, the surfaces a stop ends, and `wordmark` is only
/// on `startup` and names a valid lettering. A surface's `preset` is not checked
/// here, because a layer may name a row another layer defines; [`check_refs`] does that on the
/// merged view.
pub fn check(path: &Path, layer: &toml::Table) -> Result<()> {
    crate::fx_startup::check_surfaces(path, layer)?;
    if let Some(rows) = layer.get("fxPresets").and_then(toml::Value::as_table) {
        for (name, row) in rows {
            let Some(row) = row.as_table() else {
                bail!("fxPresets.{name} in {}: must be a table", path.display());
            };
            if let Some(effect) = row.get("effect") {
                ensure!(
                    effect
                        .as_str()
                        .is_some_and(|text| EFFECT_NAMES.contains(&text)),
                    "fxPresets.{name}.effect in {}: {effect} is not one of {}",
                    path.display(),
                    EFFECT_NAMES.join(", ")
                );
            }
            if let Some(easing) = row.get("easing") {
                ensure!(
                    easing
                        .as_str()
                        .is_some_and(|text| EASING_NAMES.contains(&text)),
                    "fxPresets.{name}.easing in {}: {easing} is not one of {}",
                    path.display(),
                    EASING_NAMES.join(", ")
                );
            }
            if let Some(ms) = row.get("durationMs") {
                ensure!(
                    ms.as_integer().is_some_and(|n| n >= 0),
                    "fxPresets.{name}.durationMs in {}: {ms} must be a non-negative integer",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

/// Checks every surface's `preset` against the merged settings table. A looping effect is refused
/// on every surface but `toolRunning`/`compacting` whatever the view; an unresolved name errors
/// only when `complete` (trusted view), which alone has the project's `fxPresets` rows.
pub fn check_refs(merged: &toml::Table, complete: bool) -> Result<()> {
    let Some(surfaces) = merged.get("fx").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    let rows = merged
        .get("fxPresets")
        .cloned()
        .unwrap_or_else(|| toml::Value::Table(toml::Table::new()));
    let presets: FxPresetsSettings = rows.try_into()?;
    for (name, surface) in surfaces {
        let Some(preset) = surface.as_table().and_then(|table| table.get("preset")) else {
            continue;
        };
        let Some((effect, ..)) = preset.as_str().and_then(|text| presets.get(text)) else {
            ensure!(!complete, "fx.{name}.preset: {preset} is not a preset"); continue;
        };
        ensure!(
            !LOOPING_EFFECTS.contains(&effect)
                || matches!(name.as_str(), "toolRunning" | "compacting"),
            "fx.{name}.preset: {preset} plays the looping effect {effect}; only toolRunning and compacting can name a looping effect, because nothing else stops it"
        );
    }
    Ok(())
}

impl Group for FxSettings {
    type Doc = Settings;
    const KEY: &'static str = "fx";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Animations. `fx.<surface>` names the preset a surface plays, which part of its entry it paints,
# and whether it replays. A preset is built in (`fxPresets` lists them) or a row of `fxPresets`.
# `panel.motion` switches every one off. Preset, part and effect names are validated at load.
[startup]
preset = "typewriter880"
part = "whole"
loop = false

[newMessage]
preset = "fade250"
part = "whole"
loop = false

[toolDone]
preset = "fade200"
part = "header"
loop = false

[toolFailed]
preset = "pulse300"
part = "header"
loop = false

[toolRunning]
preset = "none"
part = "header"
loop = false

[panelOpen]
preset = "sweepIn150"
part = "whole"
loop = false

[panelClose]
preset = "sweepIn150"
part = "whole"
loop = false

[popupOpen]
preset = "fadeIn100"
part = "whole"
loop = false

[askPicker]
preset = "fadeIn100"
part = "whole"
loop = false

[error]
preset = "fade400"
part = "whole"
loop = false

[compaction]
preset = "sweepIn300"
part = "whole"
loop = false

[childFinished]
preset = "fade300"
part = "whole"
loop = false

[tabSwitch]
preset = "fade120"
part = "whole"
loop = false

[footerActivity]
preset = "sweepIn300"
part = "whole"
loop = false

[topbarUsage]
preset = "sweepIn300"
part = "whole"
loop = false

[compacting]
preset = "none"
part = "whole"
loop = false

[newRow]
preset = "fade250"
part = "whole"
loop = false
"#;
}

impl Group for FxPresetsSettings {
    type Doc = Settings;
    const KEY: &'static str = "fxPresets";
    const ROWS: &'static [SettingMeta] = ROWS;
    // No shipped user presets: the built-ins are `BUILTIN_PRESETS`, listed by `ROWS`.
    const DEFAULTS: &'static str = "";
}

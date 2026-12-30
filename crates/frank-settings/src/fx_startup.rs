//! The startup logo's settings, `fx.startup.preset` and `fx.startup.wordmark`, and the built-in
//! presets made for it: `glowsweep600`, `drop720`, `typewriter880`, `morph880` and `hairline800`.

use super::*;
use crate::fx::{EASING_NAMES, EFFECT_NAMES, FxSlotSettings};

/// Wordmark lettering names `fx.startup.wordmark` may take.
pub const WORDMARK_NAMES: &[&str] = &["serif", "block"];

/// The lettering `fx.<surface>.wordmark` reads as, defaulting to `serif` when unset.
pub fn wordmark_value(entry: &FxSlotSettings) -> String {
    entry
        .wordmark
        .clone()
        .unwrap_or_else(|| "serif".to_owned())
}

/// Checks every `fx.<surface>` row of one layer: `loop = true` only on the surfaces a stop ends,
/// and `wordmark` only on `startup` and only with a name in [`WORDMARK_NAMES`].
pub fn check_surfaces(path: &Path, layer: &toml::Table) -> Result<()> {
    let Some(surfaces) = layer.get("fx").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    for (name, value) in surfaces {
        let table = value.as_table();
        let loops = table
            .and_then(|table| table.get("loop"))
            .and_then(toml::Value::as_bool);
        if loops == Some(true) && !matches!(name.as_str(), "toolRunning" | "compacting") {
            bail!(
                "fx.{name}.loop in {}: only toolRunning and compacting have a moment that ends, so `loop` would replay for ever",
                path.display()
            );
        }
        let Some(wordmark) = table.and_then(|table| table.get("wordmark")) else {
            continue;
        };
        ensure!(
            name == "startup",
            "fx.{name}.wordmark in {}: only fx.startup carries a wordmark",
            path.display()
        );
        ensure!(
            wordmark
                .as_str()
                .is_some_and(|text| WORDMARK_NAMES.contains(&text)),
            "fx.{name}.wordmark in {}: {wordmark} is not one of {}",
            path.display(),
            WORDMARK_NAMES.join(", ")
        );
    }
    Ok(())
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "fx.startup.preset",
        category: Category::Appearance,
        ty: SettingTy::Str,
        default: "typewriter880",
        doc: "The preset the startup logo plays when the chat opens, over the FRANK letters from the starting frame on. `none` plays nothing. The ten startup choices, in order: `coalesce900`, `bloom900`, `ignition900`, `scanline800`, `bootscan900`, `glowsweep600`, `drop720`, `typewriter880`, `morph880`, `hairline800` (the last two animate the serif letters; with `fx.startup.wordmark = \"block\"` they play the glow sweep). The default is `typewriter880`. Names a preset in `fxPresets`, built in or user-defined; a name no table defines is a settings error.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fx.startup.wordmark",
        category: Category::Appearance,
        ty: SettingTy::Enum(WORDMARK_NAMES),
        default: "serif",
        doc: "The lettering the startup wordmark is drawn in: `serif` (the default) draws the FRANK letters in the pixel-serif cut, `block` draws the block letters. A chat under 41 columns or shorter than 9 rows has no room for the serif letters and draws the small block ones. It applies only while the wordmark shows (`chat.startupWordmark`).",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.glowsweep600.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "glowsweep",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.glowsweep600.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "600",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.glowsweep600.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "quadOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.drop720.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "drop",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.drop720.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "720",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.drop720.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "cubicOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.typewriter880.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "typewriter",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.typewriter880.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "880",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.typewriter880.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "quartOut",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.morph880.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "morph",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.morph880.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "880",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.morph880.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "linear",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.hairline800.effect",
        category: Category::Appearance,
        ty: SettingTy::Enum(EFFECT_NAMES),
        default: "hairline",
        doc: "The effect this preset plays. `none` plays nothing. A user `fxPresets` row of the same name replaces this built-in.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.hairline800.durationMs",
        category: Category::Appearance,
        ty: SettingTy::Int,
        default: "800",
        doc: "How long this preset runs, in milliseconds.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "fxPresets.hairline800.easing",
        category: Category::Appearance,
        ty: SettingTy::Enum(EASING_NAMES),
        default: "linear",
        doc: "The easing curve this preset follows over its duration.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
];

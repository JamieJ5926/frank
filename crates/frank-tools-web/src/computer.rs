//! The `computer_*` tools' names. The tools themselves are built by `frank_computer`.

use std::sync::Arc;

use frank_types::ToolName;

pub const SNAPSHOT: ToolName = ToolName::new("computer_snapshot");
pub const CLICK: ToolName = ToolName::new("computer_click");
pub const TYPE: ToolName = ToolName::new("computer_type");
pub const WINDOWS: ToolName = ToolName::new("computer_windows");
pub const SCREENSHOT: ToolName = ToolName::new("computer_screenshot");
pub const KEY: ToolName = ToolName::new("computer_key");
pub const SCROLL: ToolName = ToolName::new("computer_scroll");
pub const SET_VALUE: ToolName = ToolName::new("computer_set_value");
pub const RUN: ToolName = ToolName::new("computer_run");

use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};

pub fn snapshot_entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: SNAPSHOT,
        build: |env: &ToolEnv<'_, C, H>| build(SNAPSHOT, frank_computer::tool::snapshot_tool, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn click_entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: CLICK,
        build: |env: &ToolEnv<'_, C, H>| build(CLICK, frank_computer::tool::click_tool, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn type_entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: TYPE,
        build: |env: &ToolEnv<'_, C, H>| build(TYPE, frank_computer::tool::type_tool, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn windows_entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: WINDOWS,
        build: |env: &ToolEnv<'_, C, H>| build(WINDOWS, frank_computer::tool::windows_tool, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn screenshot_entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: SCREENSHOT,
        build: |env: &ToolEnv<'_, C, H>| build(SCREENSHOT, frank_computer::tool::screenshot_tool, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn key_entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: KEY,
        build: |env: &ToolEnv<'_, C, H>| build(KEY, frank_computer::tool::key_tool, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn scroll_entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: SCROLL,
        build: |env: &ToolEnv<'_, C, H>| build(SCROLL, frank_computer::tool::scroll_tool, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn set_value_entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: SET_VALUE,
        build: |env: &ToolEnv<'_, C, H>| build(SET_VALUE, frank_computer::tool::set_value_tool, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn run_entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: RUN,
        build: |env: &ToolEnv<'_, C, H>| build(RUN, frank_computer::tool::run_tool, env),
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C, H>(
    _name: frank_types::ToolName,
    make: fn(Arc<frank_computer::ComputerHost>) -> Box<dyn frank_tool_trait::types::AgentTool>,
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    let Some(host) = env.host.handles.get::<frank_computer::ComputerHost>() else {
        return Ok(None);
    };
    Ok(Some(ToolDefinition {
        tool: make(host),
        prompt_snippet: None,
    }))
}

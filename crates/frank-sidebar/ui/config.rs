//! Host config the column reads, set by the chat before the first paint.

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

struct Host {
    orch_store: Option<OsString>,
    gate_root: Option<OsString>,
    gate_receipt_root: Option<OsString>,
    gate_slot_dir: Option<OsString>,
    gate_slots: Option<usize>,
    agents_active_only: bool,
    agents_playbook_tag: bool,
    agents_group_by_playbook: bool,
    agents_scope_all: bool,
    start_dir: Option<PathBuf>,
    agents_wide_cols: usize,
    agents_chat_split: bool,
    agents_chat_split_hint: Option<String>,
    agents_chat_split_focus_hint: Option<String>,
    agents_chat_split_notice: Option<String>,
    agents_meter: bool,
    live_line: bool,
    waiting_secs: u64,
    waiting_view: bool,
    agents_idle_secs: u64,
    usage_range: Cow<'static, str>,
    usage_graph: Cow<'static, str>,
}

/// `panel.waitingSecs` and `panel.waitingView` are set by the host before the first paint.
static HOST: Mutex<Host> = Mutex::new(Host {
    orch_store: None,
    gate_root: None,
    gate_receipt_root: None,
    gate_slot_dir: None,
    gate_slots: None,
    agents_active_only: false,
    agents_playbook_tag: false,
    agents_group_by_playbook: false,
    agents_scope_all: false,
    start_dir: None,
    // Mirrors the panel defaults until the host pushes the settings.
    agents_wide_cols: 96,
    agents_chat_split: false,
    agents_chat_split_hint: None,
    agents_chat_split_focus_hint: None,
    agents_chat_split_notice: None,
    agents_meter: true,
    live_line: true,
    waiting_secs: 0,
    waiting_view: false,
    agents_idle_secs: 0,
    usage_range: Cow::Borrowed("day"),
    usage_graph: Cow::Borrowed("stacked"),
});

/// The token totals the Usage tab draws, set by the host from the metrics index when
/// `panel.usageTokens` is on. `None` draws no token block.
static TOKEN_USAGE: Mutex<Option<Arc<TokenView>>> = Mutex::new(None);

/// The token usage the Usage tab draws: one `ranges` entry per range tab. The tab draws the shown
/// range's totals, tables and bucket rows.
#[derive(Clone, Debug)]
pub struct TokenView {
    pub ranges: Vec<TokenRangeView>,
}

/// One row of token counts keyed by model or seat. `cost_nano_usd` is `None` when no call priced it.
/// `failed` is the calls that did not end ok, `None` when the sender did not count them.
#[derive(Clone, Debug)]
pub struct TokenRow {
    pub key: String,
    pub calls: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    pub cost_nano_usd: Option<i64>,
    pub failed: Option<u64>,
    /// Paid-kind cost in nano-dollars; `None` when the sender did not carry the split.
    pub paid_cost_nano_usd: Option<i64>,
    /// Account-kind calls at list price in nano-dollars; never added to `paid_cost_nano_usd`.
    pub list_cost_nano_usd: Option<i64>,
    /// Input + output + cache tokens of the account-kind calls.
    pub account_tokens: Option<u64>,
    /// The account use text; `None` when the sender did not carry it.
    pub account_use: Option<String>,
}

/// One range of the Usage tab's token graphs: `label` names it (`1h`, `12h`, `day`, `week`), `series`
/// is oldest first with one bucket every `bucket_ms`, and the `by_*` rows hold one row per model,
/// seat and lane. `rest_models` and `rest_seats` are the rows `by_model` and `by_seat` folded into
/// their `other` row, most used first; empty when nothing was folded.
#[derive(Clone, Debug)]
pub struct TokenRangeView {
    pub label: String,
    pub span_ms: u64,
    pub bucket_ms: u64,
    pub totals: TokenRow,
    pub series: Vec<TokenBucketView>,
    pub by_model: Vec<TokenRow>,
    pub rest_models: Vec<TokenRow>,
    pub by_seat: Vec<TokenRow>,
    pub rest_seats: Vec<TokenRow>,
    pub by_lane: Vec<TokenRow>,
}

/// One time bucket of the series. `total` is input + output + cache read + cache write; reasoning is
/// already in output. `label` is the bucket's UTC label.
#[derive(Clone, Debug)]
pub struct TokenBucketView {
    pub at_ms: u64,
    /// Every token of the bucket: the bucket rows show this figure.
    pub total: u64,
    /// The four sections the stacked columns draw, in segment order.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// The bucket's summed cost in nano-dollars; None when no call in the bucket has a known cost.
    pub cost_nano_usd: Option<i64>,
    pub label: String,
}

pub fn set_token_usage(view: Option<TokenView>) {
    *TOKEN_USAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = view.map(Arc::new);
}

pub(crate) fn token_usage() -> Option<Arc<TokenView>> {
    TOKEN_USAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

fn host() -> std::sync::MutexGuard<'static, Host> {
    HOST.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn set_orch_store(path: PathBuf) {
    host().orch_store = Some(path.into_os_string());
}

/// `root` feeds both the gate root and the receipt root. `None` clears each.
pub fn set_gate_paths(root: Option<PathBuf>, slot_dir: Option<PathBuf>, slots: Option<usize>) {
    let mut host = host();
    let root = root.map(PathBuf::into_os_string);
    host.gate_receipt_root = root.clone();
    host.gate_root = root;
    host.gate_slot_dir = slot_dir.map(PathBuf::into_os_string);
    host.gate_slots = slots;
}

pub fn set_agents_active_only(on: bool) {
    host().agents_active_only = on;
}

pub fn set_agents_wide_cols(cols: usize) {
    host().agents_wide_cols = cols;
}

/// Minimum docked body width, in cells, for `panel.agentsChatSplit` to draw.
pub fn agents_wide_cols() -> usize {
    host().agents_wide_cols
}

/// The requested `panel.agentsChatSplit` preference, even while the panel is too narrow to split.
pub fn agents_chat_split_enabled() -> bool {
    host().agents_chat_split
}

/// Applies the host's preference without touching the open lane or the Agents tree.
pub fn set_agents_chat_split_enabled(on: bool) {
    host().agents_chat_split = on;
}

/// The host's bound key and label for the split shortcut on the Agents and Home tabs; `None` hides it.
pub fn set_agents_chat_split_hint(hint: Option<String>) {
    host().agents_chat_split_hint = hint;
}

/// The host's bound key and label for switching between the visible Agents panes.
pub fn set_agents_chat_split_focus_hint(hint: Option<String>) {
    host().agents_chat_split_focus_hint = hint;
}

/// A standalone settings-save error replaces the shortcut hint until the next attempt.
pub fn set_agents_chat_split_notice(notice: Option<String>) {
    host().agents_chat_split_notice = notice;
}

pub fn set_agents_meter(on: bool) {
    host().agents_meter = on;
}

/// `panel.density` is `cozy` on, which draws each lane's last tool under its row.
pub fn set_agents_live_line(on: bool) {
    host().live_line = on;
}

pub fn set_agents_playbook_tag(on: bool) {
    host().agents_playbook_tag = on;
}

/// `panel.agentsGroupByPlaybook`: the Agents tree groups its rows under one header per playbook.
pub fn set_agents_group_by_playbook(on: bool) {
    host().agents_group_by_playbook = on;
}

/// `panel.agentsScope` is `all`: the Agents tree shows every project. Off (`cwd`) keeps the start dir's rows.
pub fn set_agents_scope_all(on: bool) {
    host().agents_scope_all = on;
}

/// The chat's start directory, which the Agents tree scopes its rows to.
pub fn set_start_dir(dir: PathBuf) {
    host().start_dir = Some(dir);
}

pub fn set_waiting_secs(v: u64) {
    host().waiting_secs = v;
}

pub fn set_waiting_view(on: bool) {
    host().waiting_view = on;
}

pub fn set_agents_idle_secs(v: u64) {
    host().agents_idle_secs = v;
}

pub fn agents_idle_secs() -> u64 {
    host().agents_idle_secs
}

pub fn waiting_secs() -> u64 {
    host().waiting_secs
}

pub(crate) fn waiting_view() -> bool {
    host().waiting_view
}

/// `panel.usageRange` and `panel.usageGraph` are the Usage tab's starting range and graph.
pub fn set_usage_view(range: &str, graph: &str) {
    let mut host = host();
    host.usage_range = Cow::Owned(range.to_owned());
    host.usage_graph = Cow::Owned(graph.to_owned());
}

pub(crate) fn usage_view() -> (String, String) {
    let host = host();
    (host.usage_range.to_string(), host.usage_graph.to_string())
}

pub(crate) fn orch_store() -> Option<OsString> {
    host().orch_store.clone()
}

pub(crate) fn gate_root() -> Option<OsString> {
    host().gate_root.clone()
}

pub(crate) fn gate_receipt_root() -> Option<OsString> {
    host().gate_receipt_root.clone()
}

pub(crate) fn gate_slot_dir() -> Option<OsString> {
    host().gate_slot_dir.clone()
}

pub(crate) fn gate_slots() -> Option<usize> {
    host().gate_slots
}

pub fn agents_active_only() -> bool {
    host().agents_active_only
}

pub(crate) fn agents_chat_split_at(width: u16) -> bool {
    let host = host();
    host.agents_chat_split && usize::from(width) >= host.agents_wide_cols
}

pub(crate) fn agents_chat_split_hint() -> Option<String> {
    let host = host();
    host.agents_chat_split_notice.as_ref().or(host.agents_chat_split_hint.as_ref()).cloned()
}

/// Home's footer under its AGENTS area, `width` cells wide: the notice or hint `agents_chat_split_hint` reads. With the
/// split on and a chat open in a body too narrow to split, the hint says the width the split needs; a notice still wins.
pub(crate) fn agents_chat_split_footer(width: u16, chat_open: bool) -> Option<String> {
    let host = host();
    if let Some(notice) = &host.agents_chat_split_notice {
        return Some(notice.clone());
    }
    let hint = host.agents_chat_split_hint.clone();
    if !(host.agents_chat_split && chat_open && usize::from(width) < host.agents_wide_cols) {
        return hint;
    }
    // An unbound toggle key has no hint; the width the split needs is still said.
    let alone = format!("chat alone below {} columns", host.agents_wide_cols);
    Some(match hint {
        Some(hint) => format!("{alone} · {hint}"),
        None => alone,
    })
}

pub(crate) fn agents_chat_split_focus_hint() -> Option<String> {
    host().agents_chat_split_focus_hint.clone()
}

pub(crate) fn agents_meter() -> bool {
    host().agents_meter
}

pub(crate) fn agents_live_line() -> bool {
    host().live_line
}

pub(crate) fn agents_playbook_tag() -> bool {
    host().agents_playbook_tag
}

pub(crate) fn agents_group_by_playbook() -> bool {
    host().agents_group_by_playbook
}

pub(crate) fn agents_scope_all() -> bool {
    host().agents_scope_all
}

pub(crate) fn start_dir() -> Option<PathBuf> {
    host().start_dir.clone()
}

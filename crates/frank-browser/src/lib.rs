//! `browser_session`: one native Chrome DevTools Protocol page per tab, behind one agent tool.
//!
//! It launches a local Chrome or Chromium and keeps one page per tab. A caller addresses a tab by
//! name (default `main`) or by its generated id, and the actions are open, navigate, goto, observe,
//! click, type, fill, press, screenshot, evaluate, extract, and close. Navigation is gated by
//! [`NavigationPolicy`] before any URL reaches Chromium and again on every request Chromium pauses.
//!
//! Source: old Frank b134a9536, crates/frank_browser/src/{lib,cdp,cdp_transport,accessibility,
//! session,navigation,protocol,host}.rs, plus `tool.rs` which is new here. Three donor pieces are
//! gone:
//!
//! - `browser_read` and its bun child. earlier Frank serves that tool from its bundled
//!   `assets/ext/browser/browser.ts` piece, so a second tool of that name would be a duplicate.
//! - The `frank_natives::fetch::preflight` navigation gate, absent from earlier Frank; `navigation` owns
//!   the address classification now.
//! - The `SidecarHost` registration seam; [`session_tool`] is the whole
//!   surface a caller wires.

mod accessibility;
mod cdp;
mod navigation;
mod session;

pub mod host;
pub mod protocol;
pub mod tool;

pub use cdp::{BROWSER_CANDIDATES, browser_binary};
pub use host::{BrowserHost, CdpTimeouts};
pub use navigation::NavigationPolicy;
pub use protocol::{
    BrowserError, SESSION_DESCRIPTION, SESSION_TOOL, SessionAction, session_arguments,
    session_schema,
};
pub use tool::session_tool;

//! One tab: its attached CDP page, and a handle to the shared Chrome it lives in.
//!
//! Source: old Frank b134a9536, crates/frank_browser/src/session.rs. Dropped with the `browser_read`
//! sidecar path: `legacy_type_text`, the replace-semantics selector typing only the id-addressed
//! `type` caller used (the parity `type` action appends through real input instead).

use std::sync::Arc;

use serde_json::Value;

use crate::cdp::{self, CdpPage, Chrome};
use crate::host::CdpTimeouts;
use crate::navigation::NavigationPolicy;

pub(crate) struct PageSession {
    page: CdpPage,
    /// Keeps the shared Chrome alive while this tab is open; the last tab dropped ends it.
    _chrome: Arc<Chrome>,
}

impl PageSession {
    /// Open one gated page as a new tab in the shared Chrome.
    pub(crate) async fn open_with_policy(
        chrome: Arc<Chrome>,
        policy: NavigationPolicy,
        cdp_queue_depth: usize,
        cdp_frame_max_bytes: usize,
        timeouts: CdpTimeouts,
    ) -> Result<Self, String> {
        let page = cdp::open_page(
            &chrome,
            policy,
            cdp_queue_depth,
            cdp_frame_max_bytes,
            timeouts,
        )
        .await?;
        Ok(Self {
            page,
            _chrome: chrome,
        })
    }

    /// The committed main-frame URL of this tab.
    pub(crate) fn url(&self) -> Option<String> {
        self.page.url()
    }

    pub(crate) async fn navigate(&mut self, url: &str) -> Result<(), String> {
        self.page.navigate(url).await
    }

    pub(crate) async fn observe(&mut self, name: &str) -> Result<Value, String> {
        self.page.observe(name).await
    }

    pub(crate) async fn click_target(
        &mut self,
        reference: Option<&str>,
        selector: Option<&str>,
    ) -> Result<(), String> {
        self.page.click_target(reference, selector).await
    }

    pub(crate) async fn type_target(
        &mut self,
        reference: Option<&str>,
        selector: Option<&str>,
        text: &str,
    ) -> Result<(), String> {
        self.page.type_target(reference, selector, text).await
    }

    pub(crate) async fn fill_target(
        &mut self,
        reference: Option<&str>,
        selector: Option<&str>,
        value: &str,
    ) -> Result<(), String> {
        self.page.fill_target(reference, selector, value).await
    }

    pub(crate) async fn press_target(
        &mut self,
        reference: Option<&str>,
        selector: Option<&str>,
        key: &str,
    ) -> Result<(), String> {
        self.page.press_target(reference, selector, key).await
    }

    pub(crate) async fn screenshot(&mut self, path: Option<&str>) -> Result<String, String> {
        self.page.screenshot(path).await
    }

    pub(crate) async fn evaluate(&mut self, expression: &str) -> Result<Value, String> {
        self.page.evaluate_value(expression).await
    }

    pub(crate) async fn extract(&mut self) -> Result<String, String> {
        self.page.extract().await
    }
}

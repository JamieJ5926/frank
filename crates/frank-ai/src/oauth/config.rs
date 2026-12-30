//! The endpoints and client of one OAuth login, and the flow that performs it. Claude's values come
//! from the `[login.anthropic]` settings, which ship the public client of Anthropic's own command-line
//! tool, so a login from Frank is the same kind of login. An xAI login runs RFC 8628's
//! device flow, and its values come from the `[login.xai]` settings.

use anyhow::{Result, bail};

/// How a login gets the user's authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginFlow {
    /// Browser PKCE with a loopback callback. Claude uses this.
    Browser {
        authorize_url: String,
        callback_port: u16,
        /// The path of the loopback redirect the login listens on, e.g. `/callback`.
        callback_path: String,
        /// Seconds the login waits for the sign-in callback before it gives up.
        callback_timeout_secs: u64,
        /// Seconds the callback listener waits on one connection before it drops it.
        callback_connection_secs: u64,
    },
    /// RFC 8628 device code. xAI uses this. The verification URL comes from the device response.
    Device {
        poll_interval_secs: u64,
        device_timeout_secs: u64,
    },
}

/// Where a login is performed and how its tokens are refreshed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginConfig {
    /// The provider this login is for, e.g. `anthropic`, `xai` or `chatgpt`. It picks the wire
    /// the exchange and the refresh speak.
    pub provider: String,
    pub token_url: String,
    pub client_id: String,
    pub scope: String,
    /// A token is refreshed this many seconds before it expires, so a request never starts with
    /// a token that dies mid-flight.
    pub refresh_skew_secs: u64,
    /// Extra query parameters appended to the authorize URL, on top of the flow's own.
    pub extra_query: Vec<(String, String)>,
    pub flow: LoginFlow,
}

impl LoginConfig {
    /// The browser flow's authorize URL and callback port. A login configured for the device flow has
    /// neither, so asking for them is an error.
    pub fn browser(&self) -> Result<(&str, u16)> {
        match &self.flow {
            LoginFlow::Browser {
                authorize_url,
                callback_port,
                ..
            } => Ok((authorize_url, *callback_port)),
            LoginFlow::Device { .. } => {
                bail!("this login is configured for the device flow, not the browser flow")
            }
        }
    }

    /// The browser flow's callback timeout and per-connection limit, in seconds. A login configured
    /// for the device flow has neither, so asking for them is an error.
    pub fn callback_limits(&self) -> Result<(u64, u64)> {
        match &self.flow {
            LoginFlow::Browser {
                callback_timeout_secs,
                callback_connection_secs,
                ..
            } => Ok((*callback_timeout_secs, *callback_connection_secs)),
            LoginFlow::Device { .. } => {
                bail!("this login is configured for the device flow, not the browser flow")
            }
        }
    }

    /// The browser flow's callback path. A login configured for the device flow has none, so asking
    /// for it is an error.
    pub fn callback_path(&self) -> Result<&str> {
        match &self.flow {
            LoginFlow::Browser { callback_path, .. } => Ok(callback_path),
            LoginFlow::Device { .. } => {
                bail!("this login is configured for the device flow, not the browser flow")
            }
        }
    }

    /// The device flow's poll interval and its cap on the whole login, in seconds. A cap of zero
    /// leaves the deadline to the device response's own expiry.
    pub fn device(&self) -> Result<(u64, u64)> {
        match &self.flow {
            LoginFlow::Device {
                poll_interval_secs,
                device_timeout_secs,
            } => Ok((*poll_interval_secs, *device_timeout_secs)),
            LoginFlow::Browser { .. } => {
                bail!("this login is configured for the browser flow, not the device flow")
            }
        }
    }
}

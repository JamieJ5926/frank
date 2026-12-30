//! JSON-RPC 2.0 frames shared by the MCP client and the extension wire. One `Message`
//! covers requests, notifications, and responses in both directions; which
//! fields are set tells them apart.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The Frank codes sit in JSON-RPC's implementation range -32000 to -32099.
pub const PARSE_ERROR: i64 = -32700;
/// A JSON value that is not a JSON-RPC request.
pub const INVALID_REQUEST: i64 = -32600;
/// A method the receiver does not implement.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// Params that do not parse into the method's type.
pub const INVALID_PARAMS: i64 = -32602;
/// The handler failed, threw or panicked.
pub const INTERNAL_ERROR: i64 = -32603;
/// `frank/tools/call` while the calling agent's `extensionHostTools` is off.
pub const HOST_TOOLS_OFF: i64 = -32010;
/// `frank/tools/call` names a tool the calling agent is not offered.
pub const UNKNOWN_TOOL: i64 = -32011;
/// `sessionId` names no session this instance serves.
pub const UNKNOWN_SESSION: i64 = -32012;
/// `frank/command` names a command the extension did not declare.
pub const UNKNOWN_COMMAND: i64 = -32020;
/// `frank/hook` for an event the extension did not declare.
pub const HOOK_NOT_DECLARED: i64 = -32021;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Message {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Message {
    pub fn request(id: u64, method: &str, params: Option<Value>) -> Self {
        Self::request_with(Value::from(id), method, params)
    }

    /// A request whose id is any JSON value, as an extension sends its own requests.
    pub fn request_with(id: Value, method: &str, params: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id: Some(id),
            method: Some(method.into()),
            params,
            ..Self::default()
        }
    }

    pub fn notification(method: &str, params: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            method: Some(method.into()),
            params,
            ..Self::default()
        }
    }

    pub fn result(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id: Some(id),
            result: Some(result),
            ..Self::default()
        }
    }

    pub fn error(id: Value, code: i64, message: String) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id: Some(id),
            error: Some(RpcError { code, message }),
            ..Self::default()
        }
    }

    /// One newline-terminated line, the framing MCP stdio uses.
    pub fn line(&self) -> Result<String, serde_json::Error> {
        let mut text = serde_json::to_string(self)?;
        text.push('\n');
        Ok(text)
    }
}

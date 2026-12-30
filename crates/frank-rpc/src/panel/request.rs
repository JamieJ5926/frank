//! What a [`Site`] is handed and what it answers. The server reads the head and the body, checks the
//! Host header and keeps the socket; a site sees one parsed [`Request`] and returns one [`Reply`]:
//! fixed bytes, or a stream the server runs on the socket.

use super::{JSON_TYPE, TEXT_TYPE};
use std::io::{self, Write};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The methods the panel answers. Any other method is refused before a site is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// One request as the server read it. `path` has no query. The path and the query are percent-decoded.
#[derive(Clone)]
pub struct Request {
    pub method: Method,
    pub path: String,
    pub query: Vec<(String, String)>,
    /// Names are lower case and values have their surrounding spaces removed.
    pub headers: Vec<(String, String)>,
    /// The body of a POST, exactly its Content-Length bytes. A GET has none.
    pub body: Vec<u8>,
    pub peer: IpAddr,
    pub(crate) cancel: Arc<AtomicBool>,
}

impl Request {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn cancel_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// The value of the first header named `name`. Pass the name in lower case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.as_str() == name)
            .map(|(_, value)| value.as_str())
    }

    /// The value of the first query parameter named `name`.
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(key, _)| key.as_str() == name)
            .map(|(_, value)| value.as_str())
    }

    /// The value of the cookie named `name`, from the Cookie header.
    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.header("cookie")?
            .split(';')
            .filter_map(|pair| pair.split_once('='))
            .find(|(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim())
    }
}

/// What a reply sends after its head.
pub enum Body {
    Bytes(Vec<u8>),
    /// Run once on the socket after the head is written. The connection closes when it returns.
    /// Its error, or a panic, ends the connection.
    Stream(Box<dyn FnOnce(&mut dyn Write) -> io::Result<()> + Send>),
}

/// One answer: a status line such as `200 OK`, the content type, extra headers and the body.
pub struct Reply {
    pub status: &'static str,
    pub kind: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Body,
}

impl Reply {
    /// A plain-text answer with the given status.
    pub fn text(status: &'static str, body: impl Into<String>) -> Self {
        Reply {
            status,
            kind: TEXT_TYPE,
            headers: Vec::new(),
            body: Body::Bytes(body.into().into_bytes()),
        }
    }

    /// A JSON answer, `200 OK`.
    pub fn json(value: &serde_json::Value) -> Self {
        Reply {
            status: "200 OK",
            kind: JSON_TYPE,
            headers: Vec::new(),
            body: Body::Bytes(value.to_string().into_bytes()),
        }
    }

    /// An answer of the given content type, `200 OK`.
    pub fn bytes(kind: &'static str, body: Vec<u8>) -> Self {
        Reply {
            status: "200 OK",
            kind,
            headers: Vec::new(),
            body: Body::Bytes(body),
        }
    }
}

/// The application the panel server hands requests to. The server answers its own routes first;
/// everything else comes here.
pub trait Site: Send + Sync {
    /// Asked before every route. `Some` is the answer, and the route is not run: a sign-in page or a
    /// refused write.
    fn stop(&self, request: &Request) -> Option<Reply>;
    /// If true, the server watches the socket during `answer` and sets the cancel token when the client closes.
    fn watches_disconnect(&self, _request: &Request) -> bool {
        false
    }
    /// Asked after the server's own routes. `None` is a 404.
    fn answer(&self, request: &Request) -> Option<Reply>;
}

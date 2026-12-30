//! The loopback listener that catches the OAuth redirect. The caller binds it before the authorize
//! URL is printed, so a browser that follows the link at once never meets a closed port. It takes
//! the first callback whose `state` matches. Anything else is answered and ignored, because a
//! stray request or a stalled connection must not end a login the user is still completing.
//! Answers ignore write errors on purpose: a browser that closes early is not a failed login.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::Url;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const HEAD_LIMIT: usize = 8 * 1024;
const PAGE_OK: &str =
    "<!doctype html><title>Frank</title><p>Login complete. You can close this tab.</p>";
const PAGE_REFUSED: &str = "<!doctype html><title>Frank</title><p>This login callback was not accepted. Return to the terminal.</p>";

/// The authorization `code` and the `state` it was issued for. The code is single-use, so this
/// has no `Debug`.
pub struct Callback {
    pub code: String,
    pub state: String,
}

/// Binds `127.0.0.1:port`. Failure names the port, the usual cause being a running login.
pub async fn bind(port: u16) -> Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| {
            format!("binding 127.0.0.1:{port} for the login callback; is the port in use?")
        })
}

/// Waits for the callback on a listener from `bind`, for at most `timeout`. A connection that
/// stalls past `per_connection` is dropped and the wait goes on.
pub async fn wait(
    listener: TcpListener,
    expected_state: &str,
    expected_path: &str,
    timeout: Duration,
    per_connection: Duration,
) -> Result<Callback> {
    match tokio::time::timeout(
        timeout,
        accept_until(listener, expected_state, expected_path, per_connection),
    )
    .await
    {
        Ok(callback) => callback,
        Err(_) => bail!("no login callback arrived within {} s", timeout.as_secs()),
    }
}

async fn accept_until(
    listener: TcpListener,
    expected_state: &str,
    expected_path: &str,
    per_connection: Duration,
) -> Result<Callback> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .context("accepting a connection on the login callback port")?;
        match tokio::time::timeout(
            per_connection,
            handle(&mut stream, expected_state, expected_path),
        )
        .await
        {
            Ok(Ok(Some(callback))) => return Ok(callback),
            Ok(Err(err)) => return Err(err),
            Ok(Ok(None)) | Err(_) => {}
        }
    }
}

/// Answers one connection. `Some` is the callback. `None` means keep waiting. `Err` means the
/// provider refused the login.
async fn handle(
    stream: &mut TcpStream,
    expected_state: &str,
    expected_path: &str,
) -> Result<Option<Callback>> {
    let Some(head) = read_head(stream).await else {
        return Ok(None);
    };
    let loopback = Ipv4Addr::LOCALHOST;
    let Some(url) = request_target(&head)
        .and_then(|target| Url::parse(&format!("http://{loopback}{target}")).ok())
    else {
        respond(stream, "400 Bad Request", PAGE_REFUSED).await;
        return Ok(None);
    };
    if url.path() != expected_path {
        respond(stream, "404 Not Found", PAGE_REFUSED).await;
        return Ok(None);
    }
    let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
    if params.get("state").map(String::as_str) != Some(expected_state) {
        respond(stream, "400 Bad Request", PAGE_REFUSED).await;
        return Ok(None);
    }
    if let Some(error) = params.get("error") {
        respond(stream, "400 Bad Request", PAGE_REFUSED).await;
        bail!("the login was refused: {error}");
    }
    let Some(code) = params.get("code").filter(|code| !code.is_empty()) else {
        respond(stream, "400 Bad Request", PAGE_REFUSED).await;
        bail!("the login callback carried no code");
    };
    respond(stream, "200 OK", PAGE_OK).await;
    Ok(Some(Callback {
        code: code.clone(),
        state: expected_state.to_owned(),
    }))
}

/// Whether a typed line can be the sign-in's answer: one token, with no whitespace, that carries a
/// `code=` query or a `#`, as `from_paste` reads them. Any other line is not for the sign-in.
pub fn looks_like_answer(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty()
        && !line.chars().any(char::is_whitespace)
        && (line.contains("code=") || line.contains('#'))
}

/// The callback a pasted line carries, checked as `handle` checks a request: the whole redirect
/// address the browser showed, or the `code#state` a provider shows on its page. The state must be
/// `expected_state`. An error names what was wrong, and the caller keeps waiting.
pub fn from_paste(line: &str, expected_state: &str) -> Result<Callback> {
    let line = line.trim();
    let (code, state) = match Url::parse(line) {
        Ok(url) if url.query().is_some() => {
            let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
            if let Some(error) = params.get("error") {
                bail!("the login was refused: {error}");
            }
            (
                params.get("code").cloned().unwrap_or_default(),
                params.get("state").cloned().unwrap_or_default(),
            )
        }
        _ => match line.split_once('#') {
            Some((code, state)) => (code.to_owned(), state.to_owned()),
            None => bail!("that is not the address from the browser's page; paste the whole address"),
        },
    };
    if state != expected_state {
        bail!("that address is from another sign-in; paste the address from this one");
    }
    if code.is_empty() {
        bail!("the pasted address carries no code; paste the whole address");
    }
    Ok(Callback {
        code,
        state: expected_state.to_owned(),
    })
}

/// Reads up to the blank line that ends the request head. `None` when the head is too large or
/// the connection ends first.
async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        if head.len() >= HEAD_LIMIT {
            return None;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        head.extend_from_slice(&chunk[..read]);
    }
    Some(String::from_utf8_lossy(&head).into_owned())
}

/// The target of a `GET` request line, or `None` for any other method.
fn request_target(head: &str) -> Option<&str> {
    let mut parts = head.lines().next()?.split_whitespace();
    match (parts.next()?, parts.next()) {
        ("GET", Some(target)) => Some(target),
        _ => None,
    }
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

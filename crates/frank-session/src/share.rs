//! `/share` and `frank share`: the session's page sealed under a fresh random key and uploaded, so
//! the link opens it and no store ever sees the key. The key rides in the link's fragment, which a
//! browser does not send to a server.
//!
//! Reference: the export share module of the reference repositories, `packages/coding-agent/src/export/share.ts` (a fresh AES-256-GCM key,
//! `[12B IV][ciphertext+tag]`, the key in the fragment, a gist through `gh` as one store and a
//! share server as the other, and the server taking a page a gist refused) at 4a780a40cd, read
//! through `docs/session-operations-export-share-fork-resume.md` ("Share" and its two stores).
//! Reshaped: the page is the standalone HTML viewer `frank --export` writes rather than a JSON
//! snapshot, gzip is not applied because no crate in the tree offers it, and the stores, the
//! viewer base and the size limit are `[share]` config keys instead of literals.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt as _;

use frank_config::app::ShareConfig;

/// The nonce AES-256-GCM takes, and the length of every sealed page's prefix.
const NONCE_LEN: usize = 12;
/// The key length AES-256-GCM takes.
const KEY_LEN: usize = 32;

/// Where a sealed page went, and the link that opens it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareLink {
    /// The link to hand out: the viewer's address with the key in the fragment.
    pub url: String,
    /// The store's own address, when it has one, so the owner can delete the page later.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_url: Option<String>,
    /// The sealed page's size in bytes.
    pub bytes: usize,
    /// What a reader should know: a store that refused and the one that took the page instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A page sealed under `key`, and the key itself, both as base64url without padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    pub key: String,
    pub blob: Vec<u8>,
}

/// Seals `page` under a fresh random key. The blob is the 12-byte nonce followed by the ciphertext
/// and its tag, which is the reference layout `[12B IV][ciphertext+tag]`.
///
/// # Errors
///
/// Returns an error when the system random source fails, which no supported host does.
pub fn seal(page: &[u8]) -> Result<Sealed> {
    let random = SystemRandom::new();
    let mut key_bytes = [0u8; KEY_LEN];
    random
        .fill(&mut key_bytes)
        .map_err(|_| anyhow!("the system random source failed"))?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    random
        .fill(&mut nonce_bytes)
        .map_err(|_| anyhow!("the system random source failed"))?;
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, &key_bytes)
            .map_err(|_| anyhow!("AES-256-GCM rejected a {KEY_LEN}-byte key"))?,
    );
    let mut blob = page.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::empty(),
        &mut blob,
    )
    .map_err(|_| anyhow!("sealing the page failed"))?;
    let mut sealed = nonce_bytes.to_vec();
    sealed.extend_from_slice(&blob);
    Ok(Sealed {
        key: URL_SAFE_NO_PAD.encode(key_bytes),
        blob: sealed,
    })
}

/// Opens a page `seal` wrote. The key is base64url without padding, as the link carries it.
///
/// # Errors
///
/// Returns an error when the key is not a key, the page is shorter than its nonce, or the tag does
/// not check, which is any page or key that was altered after sealing.
pub fn open(page: &[u8], key: &str) -> Result<Vec<u8>> {
    let key_bytes = URL_SAFE_NO_PAD
        .decode(key.trim())
        .context("the share key is not base64url")?;
    if key_bytes.len() != KEY_LEN {
        bail!("the share key is not {KEY_LEN} bytes");
    }
    let Some((nonce_bytes, ciphertext)) = page.split_at_checked(NONCE_LEN) else {
        bail!("the sealed page is shorter than its nonce");
    };
    let nonce = <[u8; NONCE_LEN]>::try_from(nonce_bytes)
        .map_err(|_| anyhow!("the sealed page's nonce is not {NONCE_LEN} bytes"))?;
    let cipher = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, &key_bytes)
            .map_err(|_| anyhow!("AES-256-GCM rejected a {KEY_LEN}-byte key"))?,
    );
    let mut sealed = ciphertext.to_vec();
    let plain = cipher
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::empty(),
            &mut sealed,
        )
        .map_err(|_| anyhow!("the key does not open this page"))?;
    Ok(plain.to_vec())
}

/// Seals `page` and uploads it to the configured store, returning the link that opens it. A gist
/// that cannot be made falls back to the server when one is configured, as the reference does.
///
/// # Errors
///
/// Returns an error when the page is over `share.maxBytes`, when the configured store fails and
/// there is no other, or when `share.store` names a store that does not exist.
pub async fn share_html(page: &str, config: &ShareConfig) -> Result<ShareLink> {
    if page.is_empty() {
        bail!("there is nothing to share: this session has no page");
    }
    let sealed = seal(page.as_bytes())?;
    if sealed.blob.len() > config.max_bytes {
        bail!(
            "the sealed page is {} bytes, over share.maxBytes of {}",
            sealed.blob.len(),
            config.max_bytes
        );
    }
    let mut note = None;
    let (id, store_url) = match config.store.as_str() {
        "gist" => match gist(&sealed.blob, config).await {
            Ok(gist) => (gist.id, Some(gist.url)),
            Err(error) if !config.server_url.is_empty() => {
                note = Some(format!(
                    "the gist store failed, so the server took the page: {error:#}"
                ));
                (server(&sealed.blob, config).await?, None)
            }
            Err(error) => {
                return Err(error).context(
                    "the gist store failed and share.serverUrl is empty, so the page has nowhere to go",
                );
            }
        },
        "server" => {
            let id = server(&sealed.blob, config).await?;
            let store_url = format!("{}/{}", config.server_url.trim_end_matches('/'), id);
            (id, Some(store_url))
        }
        other => bail!("share.store is {other:?}; it must be \"gist\" or \"server\""),
    };
    Ok(ShareLink {
        url: link(&id, &sealed.key, config, store_url.as_deref()),
        store_url,
        bytes: sealed.blob.len(),
        note,
    })
}

/// The id and the key one share link names: the key is the fragment, and the id is the last path
/// segment before it.
///
/// # Errors
///
/// Returns an error when the link carries no fragment, the key is empty, or no id is in front of
/// it.
pub fn split_link(link: &str) -> Result<(String, String)> {
    let link = link.trim();
    let (base, key) = link
        .split_once('#')
        .with_context(|| "the link carries no key: a share link ends in #<key>")?;
    let key = key.trim();
    if key.is_empty() {
        bail!("the link's key is empty");
    }
    let base = base.trim_end_matches('/');
    let id = base
        .rsplit('/')
        .next()
        .filter(|last| !last.is_empty())
        .with_context(|| "the link names no store id")?;
    Ok((id.to_owned(), key.to_owned()))
}

/// Fetches the page `link` names and opens it with the link's key. Returns the store id and the
/// page, which is the standalone HTML viewer.
///
/// The configured store is asked first; a gist that cannot be read falls back to the server when
/// `share.serverUrl` is set, as a share does the other way.
///
/// # Errors
///
/// Returns an error when the link is malformed, when the store cannot be read, or when the key
/// does not open the page it fetched.
pub async fn open_link(link: &str, config: &ShareConfig) -> Result<(String, String)> {
    let (id, key) = split_link(link)?;
    let blob = match config.store.as_str() {
        "gist" => match gist_read(&id, config).await {
            Ok(blob) => blob,
            Err(error) if !config.server_url.is_empty() => match server_read(&id, config).await {
                Ok(blob) => blob,
                Err(second) => {
                    bail!(
                        "the gist could not be read ({error:#}), and neither could the server ({second:#})"
                    )
                }
            },
            Err(error) => return Err(error),
        },
        "server" => server_read(&id, config).await?,
        other => bail!("share.store is {other:?}; it must be \"gist\" or \"server\""),
    };
    let page = open(&blob, &key)?;
    let page = String::from_utf8(page).context("the page is not UTF-8")?;
    Ok((id, page))
}

/// Reads a gist's one file and decodes the base64 the sealed page was written as.
async fn gist_read(id: &str, config: &ShareConfig) -> Result<Vec<u8>> {
    let output = tokio::process::Command::new(&config.gist_command)
        .args(["gist", "view", id, "--raw"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("running {} gist view", config.gist_command))?;
    if !output.status.success() {
        bail!(
            "{} gist view {id} failed: {}",
            config.gist_command,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    STANDARD
        .decode(text.trim())
        .context("the gist does not hold a sealed page")
}

/// GETs a sealed page back from `share.serverUrl`, under the id the share posted it as.
async fn server_read(id: &str, config: &ShareConfig) -> Result<Vec<u8>> {
    if config.server_url.is_empty() {
        bail!("share.serverUrl is empty, so the page cannot be fetched");
    }
    let url = format!("{}/{id}", config.server_url.trim_end_matches('/'));
    let response = share_client(config)?
        .get(&url)
        .send()
        .await
        .with_context(|| format!("fetching the sealed page from {url}"))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .context("reading the share endpoint's answer")?;
    if !status.is_success() {
        bail!("{url} answered {status}");
    }
    if bytes.is_empty() {
        bail!("{url} answered an empty page");
    }
    Ok(bytes.to_vec())
}

/// A gist that took a page: its id and its address.
struct Gist {
    id: String,
    url: String,
}

/// Creates a secret gist holding the sealed page as base64 text, through `share.gistCommand`.
async fn gist(blob: &[u8], config: &ShareConfig) -> Result<Gist> {
    let text = STANDARD.encode(blob);
    let mut child = tokio::process::Command::new(&config.gist_command)
        .args([
            "gist",
            "create",
            "--desc",
            &config.gist_description,
            "--filename",
            &config.gist_file_name,
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("running {} gist create", config.gist_command))?;
    let mut stdin = child
        .stdin
        .take()
        .context("the gist command took no input")?;
    stdin
        .write_all(text.as_bytes())
        .await
        .context("writing the gist page")?;
    drop(stdin);
    let output = child
        .wait_with_output()
        .await
        .context("waiting for the gist command")?;
    if !output.status.success() {
        bail!(
            "{} gist create failed: {}",
            config.gist_command,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let url = stdout
        .split_whitespace()
        .rfind(|word| word.contains("://"))
        .map(str::to_owned)
        .context("the gist command printed no address")?;
    let id = url
        .rsplit('/')
        .next()
        .filter(|last| !last.is_empty())
        .context("the gist address carries no id")?;
    Ok(Gist {
        id: id.to_owned(),
        url,
    })
}

/// The client a store request goes through, timed out after `share.timeoutSecs`.
fn share_client(config: &ShareConfig) -> Result<frank_ai::reqwest::Client> {
    frank_ai::reqwest::Client::builder()
        .timeout(Duration::from_secs(config.timeout_secs.max(1)))
        .build()
        .context("building the share client")
}

/// Posts the sealed page to `share.serverUrl` and returns the id the endpoint answered with.
async fn server(blob: &[u8], config: &ShareConfig) -> Result<String> {
    if config.server_url.is_empty() {
        bail!("share.serverUrl is empty, so the sealed page has nowhere to go");
    }
    let response = share_client(config)?
        .post(&config.server_url)
        .body(blob.to_vec())
        .send()
        .await
        .with_context(|| format!("posting the sealed page to {}", config.server_url))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .context("reading the share endpoint's answer")?;
    if !status.is_success() {
        bail!("{} answered {status}: {}", config.server_url, body.trim());
    }
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(id) = value.get("id").and_then(serde_json::Value::as_str)
        && !id.is_empty()
    {
        return Ok(id.to_owned());
    }
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        bail!("{} answered no id", config.server_url);
    }
    Ok(trimmed.to_owned())
}

/// The link a reader gets: the viewer's address for `id`, then the key as the fragment. With no
/// viewer configured the store's own address is used, so the link still carries the key.
fn link(id: &str, key: &str, config: &ShareConfig, store_url: Option<&str>) -> String {
    let base = if config.viewer_url.is_empty() {
        store_url.unwrap_or(id).to_owned()
    } else {
        config.viewer_url.replace("{id}", id)
    };
    format!("{base}#{key}")
}

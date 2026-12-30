//! The stream behind the daemon wire: one line in, one line out.
//!
//! A transport is a pair of line streams. The daemon wire never reads a frame any other way, so a
//! second transport (TCP, SSH) is a new file implementing [`Transport`], not an edit to the client
//! or the server (`AGENTS.md` rule 12). That holds now: [`Host::spawn`](crate::host::Host::spawn),
//! [`Client`](crate::client::Client) and the daemon's `server::handle` take any `T: Transport` by
//! static dispatch, and [`LineTransport`] frames any split byte stream, so a transport over a new
//! stream type is one type alias. [`UnixTransport`] is the one the daemon binds; the lane client
//! reaches a daemon through its `Connector`, which names a Unix socket on this machine, either the
//! local daemon's or the local end of a peer's forward.
//!
//! Unix is still the local socket: a 0600 file only its owner can open, so a connection on it is
//! trusted and no op is gated. TCP is [`TcpTransport`], the daemon's `daemon.listen` listener. The
//! auth gate is [`daemon::tokens_match`](crate::daemon::tokens_match), which the daemon applies to
//! a connection that is not local (`Transport::local_socket` is false), before any op runs.
//!
//! The `Transport` seam, from old Frank `crates/frank_daemon/src/transport.rs` (the Unix socket
//! half, lines 1-260).

use std::io;
use std::path::Path;
use std::sync::OnceLock;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use crate::protocol::ErrorCode;

/// The daemon-wire record cap reader, installed once by [`install_record_cap`].
static RECORD_CAP: OnceLock<fn() -> usize> = OnceLock::new();

/// Installs the reader of the daemon-wire record cap (`rpc.recordMaxBytes`). The first install
/// wins. The wire crate cannot read the settings row itself, so each binary that opens a daemon
/// connection installs its reader when it loads its settings, as `frank-panel` does
/// (`crates/frank-panel/src/settings.rs`). Until one does, opening a daemon connection panics.
pub fn install_record_cap(read: fn() -> usize) {
    let _ = RECORD_CAP.set(read);
}

/// The daemon-wire record cap, as the installed reader gives it.
pub fn record_cap() -> usize {
    RECORD_CAP
        .get()
        .expect("install_record_cap runs before a daemon connection")()
}

/// The payload of an `InvalidData` error for a record the transport refused: over the record cap,
/// or not UTF-8. Callers tell it from other `InvalidData` errors with [`is_bad_record`].
#[derive(Debug)]
pub struct BadRecord(pub(crate) String);

impl std::fmt::Display for BadRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadRecord {}

/// True when `error` is a record the transport refused, as opposed to a connection cut.
pub fn is_bad_record(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<BadRecord>())
}

/// A framed line stream. A record ends at `\n`; a `\r` before it is dropped, as `jsonl` does for
/// the stdio protocols.
pub trait Transport: Send {
    /// True for a connection on the local Unix socket, which the daemon admits without a token.
    fn local_socket(&self) -> bool {
        true
    }
    /// Writes one record. `exempt` lifts the send cap for a record the caller has sized on purpose
    /// (the `journal` reply, which `lane_client` reads with no cap).
    fn send_line(
        &mut self,
        op: &str,
        line: &str,
        exempt: bool,
    ) -> impl Future<Output = io::Result<()>> + Send;
    fn recv_line(&mut self) -> impl Future<Output = io::Result<Option<String>>> + Send;
    /// Reads and drops bytes up to and including the next `\n`, or to end of stream.
    fn discard_line(&mut self) -> impl Future<Output = io::Result<()>> + Send;
    /// Records the peer's hello minor, so the daemon sends a minor-gated error code only to a peer
    /// that can decode it.
    fn set_peer_minor(&mut self, minor: u32);
    fn peer_minor(&self) -> u32;
    /// The process id of the peer, when the accepting side could read it from the socket.
    fn peer_pid(&self) -> Option<u32> {
        None
    }
    /// Bounds each write step, flush included, by `limit`: a step that makes no progress for
    /// `limit` fails with `TimedOut`, so the caller closes the connection. `None` waits forever.
    fn set_write_timeout(&mut self, limit: Option<std::time::Duration>);
}

/// Runs one write step under the stall bound: it fails with `TimedOut` only when no progress
/// comes for `limit`, so a live peer reading slowly keeps its large reply.
async fn bounded<T>(
    limit: Option<std::time::Duration>,
    step: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    match limit {
        Some(limit) => tokio::time::timeout(limit, step).await.map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("a write stalled past {limit:?}; the peer stopped reading"),
            )
        })?,
        None => step.await,
    }
}

/// Writes all of `bytes`, each `write` call bounded by `limit` so a stall is measured per
/// progress, not over the whole record.
async fn write_stalls<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut bytes: &[u8],
    limit: Option<std::time::Duration>,
) -> io::Result<()> {
    while !bytes.is_empty() {
        let written = bounded(limit, writer.write(bytes)).await?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[written..];
    }
    Ok(())
}

/// Newline framing over a split byte stream: buffered reads, unbuffered writes flushed per record.
/// A record is the bytes up to its `\n`. A stream that ends with bytes left over is a connection
/// cut mid-record and reads as [`io::ErrorKind::UnexpectedEof`], never as a record.
pub struct LineTransport<R, W> {
    reader: BufReader<R>,
    writer: W,
    /// True when the stream is the local Unix socket. A TCP stream is not, and the daemon gates it.
    local_socket: bool,
    /// Bytes of a line read so far and not yet ended by `\n`. Held here, not in `recv_line`, so a
    /// `recv_line` future dropped by a `select!` loses nothing already consumed from the stream.
    /// A record over `max_record_bytes`, or one that is not UTF-8, fails the read and clears these
    /// bytes: the caller closes the connection, so no half record outlives its error.
    partial: Vec<u8>,
    /// The record cap, `rpc.recordMaxBytes` for the daemon's own wire, or the reply cap a caller
    /// names (`rpc.replyMaxBytes`), as the process loaded it.
    max_record_bytes: usize,
    /// The setting key the cap came from, named in the error for an over-cap record.
    cap_key: &'static str,
    /// The minor the peer named in its hello. 0 until the hello is read.
    peer_minor: u32,
    /// The bound on one record write, from `Transport::set_write_timeout`. `None` waits forever.
    write_timeout: Option<std::time::Duration>,
    /// The peer's process id, set by the accepting side. `None` until set.
    peer_pid: Option<u32>,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> LineTransport<R, W> {
    pub fn set_peer_pid(&mut self, pid: Option<u32>) {
        self.peer_pid = pid;
    }

    pub fn from_halves(
        reader: R,
        writer: W,
        local_socket: bool,
        max_record_bytes: usize,
        cap_key: &'static str,
    ) -> Self {
        Self {
            reader: BufReader::new(reader),
            writer,
            local_socket,
            partial: Vec::new(),
            max_record_bytes,
            cap_key,
            peer_minor: 0,
            write_timeout: None,
            peer_pid: None,
        }
    }
}

/// A daemon socket connection.
pub type UnixTransport = LineTransport<OwnedReadHalf, OwnedWriteHalf>;

impl UnixTransport {
    pub fn new(stream: UnixStream) -> Self {
        let (reader, writer) = stream.into_split();
        Self::from_halves(reader, writer, true, record_cap(), "rpc.recordMaxBytes")
    }

    /// Connect to a daemon socket. A missing or refused socket surfaces as the io error the caller
    /// reads as "no daemon".
    pub async fn connect(path: &Path) -> io::Result<Self> {
        Ok(Self::new(UnixStream::connect(path).await?))
    }
}

/// A daemon connection over TCP, the `daemon.listen` listener.
pub type TcpTransport =
    LineTransport<tokio::net::tcp::OwnedReadHalf, tokio::net::tcp::OwnedWriteHalf>;

impl TcpTransport {
    /// The transport over an accepted or connected TCP stream. Its peer is never local.
    pub fn new(stream: tokio::net::TcpStream) -> Self {
        let (reader, writer) = stream.into_split();
        Self::from_halves(reader, writer, false, record_cap(), "rpc.recordMaxBytes")
    }

    /// Connect to `addr`, an `ip:port` pair. A name that is not an IP address is an error.
    pub async fn connect(addr: &str) -> io::Result<Self> {
        let addr: std::net::SocketAddr = addr.parse().map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{addr:?} is not an ip:port address: {error}"),
            )
        })?;
        Ok(Self::new(tokio::net::TcpStream::connect(addr).await?))
    }
}

impl<R: AsyncRead + Unpin + Send, W: AsyncWrite + Unpin + Send> Transport for LineTransport<R, W> {
    fn set_peer_minor(&mut self, minor: u32) {
        self.peer_minor = minor;
    }

    fn peer_minor(&self) -> u32 {
        self.peer_minor
    }

    fn local_socket(&self) -> bool {
        self.local_socket
    }

    fn peer_pid(&self) -> Option<u32> {
        self.peer_pid
    }

    fn set_write_timeout(&mut self, limit: Option<std::time::Duration>) {
        self.write_timeout = limit;
    }

    async fn send_line(&mut self, op: &str, line: &str, exempt: bool) -> io::Result<()> {
        let newline = !line.ends_with('\n');
        let record = line.len() + usize::from(newline);
        if record > self.max_record_bytes && !exempt {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                BadRecord(format!(
                    "the {op} record is {record} bytes, over {} ({} bytes); it was not sent",
                    self.cap_key, self.max_record_bytes
                )),
            ));
        }
        write_stalls(&mut self.writer, line.as_bytes(), self.write_timeout).await?;
        if newline {
            write_stalls(&mut self.writer, b"\n", self.write_timeout).await?;
        }
        bounded(self.write_timeout, self.writer.flush()).await
    }

    async fn discard_line(&mut self) -> io::Result<()> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(());
            }
            let end = newline_at(available);
            let take = end.map_or(available.len(), |at| at + 1);
            self.reader.consume(take);
            if end.is_some() {
                return Ok(());
            }
        }
    }

    async fn recv_line(&mut self) -> io::Result<Option<String>> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                if self.partial.is_empty() {
                    return Ok(None);
                }
                // Half a record: the peer stopped inside it. Handing the bytes back made the caller
                // parse half a JSON line and report a decode error whose column was however much of
                // the line the socket held.
                let held = self.partial.len();
                self.partial.clear();
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "the connection closed mid-line: {held} bytes arrived with no newline to end the record"
                    ),
                ));
            }
            let end = newline_at(available);
            let take = end.map_or(available.len(), |at| at + 1);
            append(
                &mut self.partial,
                &available[..take],
                self.max_record_bytes,
                self.cap_key,
            )?;
            self.reader.consume(take);
            if end.is_some() {
                return finish_line(std::mem::take(&mut self.partial)).map(Some);
            }
        }
    }
}

/// Where the first `\n` in `bytes` is. The shipping build compiles this crate at opt-level 0, where a
/// loop written here runs unoptimised, so the search is libc's.
fn newline_at(bytes: &[u8]) -> Option<usize> {
    let start = bytes.as_ptr();
    // SAFETY: `start` and the length name `bytes`, and `memchr` reads no further.
    let found = unsafe { libc::memchr(start.cast(), i32::from(b'\n'), bytes.len()) };
    (!found.is_null()).then(|| found as usize - start as usize)
}

/// The error a client reads for a record the daemon refused as over the cap, as [`append`] wraps
/// its own refusal.
pub fn bad_record_error(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, BadRecord(message))
}

/// The one decision on a refusal the daemon sent: a `record_too_large` error is the bad-record
/// failure, and any other error stays the daemon's own. Every client maps through this.
pub fn refusal_as_bad_record(code: Option<ErrorCode>, message: &str) -> Option<io::Error> {
    (code == Some(ErrorCode::RecordTooLarge)).then(|| bad_record_error(message.to_owned()))
}

/// Appends the bytes of one record read so far, refusing the record once it would pass `cap`. A
/// refused record's bytes are dropped with the error, so the transport holds no part of a record it
/// failed.
fn append(partial: &mut Vec<u8>, bytes: &[u8], cap: usize, cap_key: &str) -> io::Result<()> {
    if partial.len() + bytes.len() > cap {
        partial.clear();
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            BadRecord(format!("line is over {cap_key} ({cap} bytes)")),
        ));
    }
    partial.extend_from_slice(bytes);
    Ok(())
}

/// The line without its `\n`, and without a `\r` before it. Bytes that are not UTF-8 are an error
/// naming the first bad offset, not a replacement character: a repaired record would carry corrupt
/// text into the decode instead of failing the connection.
fn finish_line(mut buf: Vec<u8>) -> io::Result<String> {
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            BadRecord(format!(
                "line is not UTF-8: the first invalid byte is at offset {}",
                error.utf8_error().valid_up_to()
            )),
        )
    })
}


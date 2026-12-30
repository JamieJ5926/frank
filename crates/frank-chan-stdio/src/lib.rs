//! The stdio channel adapter: each stdin line is one inbound direct message, and each outbound
//! message is one line on stdout. No network.
//!
//! The outbound line is escaped so that it stays one line: a backslash in the text is written as
//! `\\` and a newline as `\n`. A reader splits stdout on newlines and replaces each `\n` with a
//! newline and each `\\` with a backslash. A stdin line over `maxLineBytes` is dropped, and stdout gets one
//! `error: the message was too long` line in its place, so a peer that waits for a reply line is answered.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use frank_chan_types::{
    Account, Capabilities, ChanFuture, ChannelAdapter, ChannelId, ChatKind, InboundMessage,
    InboundSink, MarkdownFlavour, OutboundMessage, Receipt, Sender, Thread,
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

pub struct StdioAdapter {
    id: ChannelId,
    capabilities: Capabilities,
}

impl Default for StdioAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl StdioAdapter {
    pub fn new() -> Self {
        Self {
            id: ChannelId::new("stdio").expect("\"stdio\" is a valid channel id"),
            capabilities: Capabilities {
                edit: false,
                threads: false,
                markdown: MarkdownFlavour::Plain,
                max_length: usize::MAX,
                typing: false,
                attachments: false,
            },
        }
    }
}

fn now_ms() -> u64 {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after 1970");
    u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX)
}

impl ChannelAdapter for StdioAdapter {
    fn id(&self) -> &ChannelId {
        &self.id
    }

    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    fn receive<'a>(
        &'a self,
        account: &'a Account,
        sink: &'a dyn InboundSink,
    ) -> ChanFuture<'a, Result<()>> {
        Box::pin(async move {
            self.deliver_lines(
                BufReader::new(tokio::io::stdin()),
                &mut tokio::io::stdout(),
                account,
                sink,
            )
            .await
        })
    }

    fn send<'a>(
        &'a self,
        _account: &'a Account,
        out: OutboundMessage,
    ) -> ChanFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            write_line(&mut tokio::io::stdout(), &out.text).await?;
            Ok(Receipt {
                message_id: "stdout".to_string(),
            })
        })
    }
}

impl StdioAdapter {
    /// Delivers each non-blank line of `input` as one direct message.
    /// A line dropped for its length gets one refusal line on `out`, so a peer that waits for one reply
    /// line to each line it writes does not wait forever.
    async fn deliver_lines<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        mut input: R,
        out: &mut W,
        account: &Account,
        sink: &dyn InboundSink,
    ) -> Result<()> {
        let mut line_no: u64 = 0;
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            // Reads at most the cap plus a CR LF line end, so a line with no newline cannot grow the buffer.
            let read = (&mut input)
                .take(account.max_line_bytes.saturating_add(2))
                .read_until(b'\n', &mut bytes)
                .await?;
            if read == 0 {
                break;
            }
            line_no += 1;
            if bytes.last() != Some(&b'\n') && bytes.len() as u64 == account.max_line_bytes.saturating_add(2) {
                discard_line(&mut input).await?;
                refuse_long_line(out, line_no, account.max_line_bytes).await?;
                continue;
            }
            // The line ends at a newline; a carriage return before that newline is not text. A last
            // line with no newline keeps its bytes as they are.
            if bytes.last() == Some(&b'\n') {
                bytes.pop();
                if bytes.last() == Some(&b'\r') {
                    bytes.pop();
                }
            }
            // The cap counts the line's text, not its line end, so a line past it is dropped here.
            if bytes.len() as u64 > account.max_line_bytes {
                refuse_long_line(out, line_no, account.max_line_bytes).await?;
                continue;
            }
            // A line that is not UTF-8 keeps its readable bytes, each bad byte as U+FFFD, so one bad
            // line does not end the adapter and the lines after it are still delivered.
            let line = String::from_utf8_lossy(&bytes).into_owned();
            if line.trim().is_empty() {
                continue;
            }
            sink.deliver(InboundMessage {
                sender: Sender {
                    channel: self.id.clone(),
                    account: account.id.clone(),
                    id: "stdio".to_string(),
                    name: None,
                },
                thread: Thread {
                    chat: "local".to_string(),
                    topic: None,
                },
                kind: ChatKind::Direct,
                message_id: line_no.to_string(),
                text: line,
                mentioned: true,
                attachments: vec![],
                at_ms: now_ms(),
            })
            .await?;
        }
        Ok(())
    }
}

/// Logs a dropped line and writes the refusal line the peer reads in place of a reply.
async fn refuse_long_line<W: AsyncWrite + Unpin>(
    out: &mut W,
    line_no: u64,
    max_line_bytes: u64,
) -> std::io::Result<()> {
    eprintln!("stdin line {line_no} is over maxLineBytes ({max_line_bytes} bytes) and was dropped");
    write_line(out, "error: the message was too long").await
}

/// Reads and drops input up to and including the next newline, holding no more than one buffered chunk.
async fn discard_line<R: AsyncBufRead + Unpin>(input: &mut R) -> std::io::Result<()> {
    loop {
        let buffered = input.fill_buf().await?;
        if buffered.is_empty() {
            return Ok(());
        }
        match buffered.iter().position(|byte| *byte == b'\n') {
            Some(at) => {
                input.consume(at + 1);
                return Ok(());
            }
            None => {
                let len = buffered.len();
                input.consume(len);
            }
        }
    }
}

/// Writes one outbound message as one line. A backslash in the text is written as `\\` and a
/// newline as `\n`, so a reader splits the stream on newlines and undoes the escape.
async fn write_line<W: AsyncWrite + Unpin>(out: &mut W, text: &str) -> std::io::Result<()> {
    let escaped;
    let line = if text.contains(['\\', '\n']) {
        escaped = text.replace('\\', "\\\\").replace('\n', "\\n");
        escaped.as_str()
    } else {
        text
    };
    out.write_all(line.as_bytes()).await?;
    out.write_all(b"\n").await?;
    out.flush().await
}


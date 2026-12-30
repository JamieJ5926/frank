//! SSE byte framing shared by the streaming providers.

use anyhow::{Context as _, Result};

/// Splits a byte stream into SSE event payloads.
///
/// A line ends at a LF, a lone CR, or a CRLF pair, as the SSE grammar says. A blank line ends an
/// event, and the event's `data:` lines join with `\n`. Bytes wait in `line` until the line ends,
/// so a line split across network chunks decodes whole.
///
/// A provider stream takes its cap from the `httpStreamEventMaxBytes` setting, so one oversized
/// event fails the reply instead of growing the buffer without bound. The MCP path, built with
/// [`SseParser::message_events`], keeps its message filtering: it drops events whose `event:` name
/// is not `message`.
pub struct SseParser {
    line: Vec<u8>,
    data: Vec<String>,
    data_bytes: usize,
    event: Option<String>,
    source: Source,
    max_event_bytes: usize,
    /// Set after a CR ends a line, so an LF that opens the next chunk completes that CRLF pair
    /// instead of ending a second line.
    after_cr: bool,
    /// Set when an event not named `ping` is dispatched; `take_progress` clears it.
    dispatched: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Mcp,
    Provider,
}

impl SseParser {
    pub fn message_events(max_event_bytes: usize) -> Self {
        Self::new(Source::Mcp, max_event_bytes)
    }

    pub fn provider_events(max_event_bytes: usize) -> Self {
        Self::new(Source::Provider, max_event_bytes)
    }

    fn new(source: Source, max_event_bytes: usize) -> Self {
        Self {
            line: Vec::new(),
            data: Vec::new(),
            data_bytes: 0,
            event: None,
            source,
            max_event_bytes,
            after_cr: false,
            dispatched: false,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>> {
        let mut events = Vec::new();
        for &byte in bytes {
            let after_cr = std::mem::take(&mut self.after_cr);
            match byte {
                b'\n' if after_cr => {}
                b'\r' | b'\n' => {
                    self.end_line(&mut events)?;
                    self.after_cr = byte == b'\r';
                }
                _ => self.line.push(byte),
            }
        }
        if self.line.len() > self.max_event_bytes {
            return Err(self.too_large());
        }
        Ok(events)
    }

    /// Whether the bytes pushed since the last call were more than keepalives: they completed an
    /// event not named `ping`, or they are part of one still arriving. A comment line or a whole
    /// `ping` event is neither.
    pub fn take_progress(&mut self) -> bool {
        let pending = self.event.as_deref() != Some("ping")
            && (self.event.is_some() || !self.data.is_empty() || !self.line.is_empty());
        std::mem::take(&mut self.dispatched) || pending
    }

    /// Flushes a final line and event that the stream ended without terminating.
    pub fn finish(&mut self) -> Result<Vec<String>> {
        let mut events = Vec::new();
        if !self.line.is_empty() {
            self.end_line(&mut events)?;
        }
        self.dispatch(&mut events);
        Ok(events)
    }

    fn too_large(&self) -> anyhow::Error {
        match self.source {
            Source::Mcp => anyhow::anyhow!("MCP SSE event exceeds {} bytes", self.max_event_bytes),
            Source::Provider => anyhow::anyhow!(
                "provider stream event exceeds {} bytes; raise httpStreamEventMaxBytes",
                self.max_event_bytes
            ),
        }
    }

    fn end_line(&mut self, events: &mut Vec<String>) -> Result<()> {
        let line = std::mem::take(&mut self.line);
        let text = std::str::from_utf8(&line).context("provider stream is not UTF-8")?;
        if text.is_empty() {
            self.dispatch(events);
        } else if let Some(rest) = text.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            self.data_bytes += value.len() + usize::from(!self.data.is_empty());
            if self.data_bytes > self.max_event_bytes {
                return Err(self.too_large());
            }
            self.data.push(value.to_owned());
        } else if let Some(rest) = text.strip_prefix("event:") {
            self.event = Some(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
        }
        Ok(())
    }

    fn dispatch(&mut self, events: &mut Vec<String>) {
        let event = self.event.take();
        if self.data.is_empty() {
            return;
        }
        let skipped = self.source == Source::Mcp
            && event
                .as_deref()
                .is_some_and(|name| !name.is_empty() && name != "message");
        self.dispatched |= event.as_deref() != Some("ping");
        if !skipped {
            events.push(self.data.join("\n"));
        }
        self.data.clear();
        self.data_bytes = 0;
    }
}

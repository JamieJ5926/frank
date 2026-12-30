//! The terminal's own background colour, asked for once at startup with OSC 11.
//! The file also writes the chat's OSC 7501 program status, its rules lifted from an upstream terminal UI
//! `packages/coding-agent/src/utils/run-status.ts`.
//!
//! Lifted from the upstream TypeScript terminal UI at commit 746d995 `packages/tui/src/tui.ts` (`queryTerminalColors`),
//! `packages/tui/src/terminal-colors.ts` (`parseOscColorResponse`) and
//! `packages/coding-agent/src/modes/interactive/theme/system-theme.ts` (`terminalAppearance`).
//! The bounded stdin read follows the upstream Rust terminal UI's `theme_detect.rs`.

use std::io::{self, IsTerminal, Read, Write};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode};

use crate::sink::{self, TtyOut};
use crate::terminal::{drain_output, give_back_input};
use crate::tsp;
use crate::utils::truncate_plain;

/// The terminal's own background, as its OSC 11 answer reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalBackground {
    Light,
    Dark,
}

/// The longest the query waits, however large `chat.colorQueryTimeoutMs` is. The deadline is an
/// `Instant`, so an unbounded wait would overflow it and panic the chat at startup.
const MAX_TIMEOUT: Duration = Duration::from_secs(5);

/// Asks the terminal on stdin for its default background colour (OSC 11) and reads the answer
/// until the device attributes reply arrives or `timeout` passes. `None` when stdin or stdout is
/// not a terminal, or when the terminal reports no colour in that window.
pub fn query_background(timeout: Duration) -> Option<TerminalBackground> {
    let timeout = timeout.min(MAX_TIMEOUT);
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return None;
    }
    enable_raw_mode().ok()?;
    let answer = write_bytes(QUERY).ok().map(|()| read_answer(timeout));
    let _ = disable_raw_mode();
    let answer = answer?;
    give_back_input(&without_replies(&answer)).ok()?;
    parse_background(&String::from_utf8_lossy(&answer))
}

/// The OSC 11 colour query, then DA1. Every terminal answers DA1, so a terminal that ignores the
/// colour query still ends the wait early.
const QUERY: &[u8] = b"\x1b]11;?\x07\x1b[c";

/// The kitty keyboard flags query, `CSI ? u`, then DA1 so a terminal without the protocol still
/// ends the wait.
const KEYBOARD_QUERY: &[u8] = b"\x1b[?u\x1b[c";

fn write_bytes(bytes: &[u8]) -> io::Result<()> {
    let mut out = TtyOut::default();
    out.write_all(bytes)?;
    out.flush()?;
    // The query must be on the wire before the reply is awaited.
    drain_output();
    Ok(())
}

/// The TSP hello frame first when `native_surface` is on, then `KEYBOARD_QUERY`.
fn write_query(native_surface: bool) -> io::Result<()> {
    if native_surface {
        write_bytes(&tsp::hello_query())?;
    }
    write_bytes(KEYBOARD_QUERY)
}

/// Whether the terminal speaks the kitty keyboard protocol. Call it after `install_splice` with the
/// pump running: `read_answer` reads fd 0, which the splice makes the pty the pump feeds. Raw mode must already be on.
/// With `native_surface` the hello frame goes first, and the probe records whether the terminal answered it
/// as a native surface before DA1 (`tsp::native_surface`).
pub fn keyboard_query(timeout: Duration, native_surface: bool) -> bool {
    let timeout = timeout.min(MAX_TIMEOUT);
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return false;
    }
    if native_surface {
        tsp::take_inbound();
    }
    tsp::collect(native_surface);
    let answer = write_query(native_surface)
        .ok()
        .map(|()| read_answer(timeout));
    tsp::collect(false);
    tsp::set_native_surface(native_surface && tsp::hello_supported(&tsp::take_inbound()));
    let Some(answer) = answer else {
        return false;
    };
    if give_back_input(&without_replies(&answer)).is_err() {
        return false;
    }
    has_kitty_flags_reply(&answer)
}

/// Reads stdin until a DA1 reply, the timeout, or a hang-up. Raw mode must be on, or the answer
/// waits in the tty line buffer and is never read.
fn read_answer(timeout: Duration) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let mut answer = Vec::new();
    let mut buf = [0u8; 256];
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let mut fd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = libc::c_int::try_from(remaining.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `fd` is one valid pollfd and the count is 1.
        let ready = unsafe { libc::poll(&mut fd, 1, millis) };
        if ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if ready <= 0 {
            break;
        }
        if fd.revents & libc::POLLIN != 0 {
            match io::stdin().read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => answer.extend_from_slice(&buf[..n]),
            }
            if has_device_attributes_reply(&answer) {
                break;
            }
        }
        if fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }
    }
    drain_pending_input(&mut answer);
    answer
}

/// Reads whatever the terminal still has queued into `answer`. The caller hands back what is not
/// a reply, so keystrokes typed before the key reader starts reach the chat.
fn drain_pending_input(answer: &mut Vec<u8>) {
    let mut buf = [0u8; 256];
    loop {
        let mut fd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `fd` is one valid pollfd and the count is 1. A zero timeout never blocks.
        let ready = unsafe { libc::poll(&mut fd, 1, 0) };
        if ready <= 0 || fd.revents & libc::POLLIN == 0 {
            break;
        }
        match io::stdin().read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => answer.extend_from_slice(&buf[..n]),
        }
    }
}

/// `bytes` without the replies the startup queries asked for: a DA1 or kitty reply `ESC [ ?
/// <digits and ;> c` or `u`, and an OSC 11 reply `ESC ] 11 ; ... BEL` or `ESC \`. What is left is
/// keystrokes. A typed Enter that reached the tty before raw mode arrives as LF, since the cooked
/// tty maps CR to LF on input (ICRNL) and the mapping is not undone; it goes back as CR, so the
/// chat reads Enter and submits the line instead of inserting a newline.
fn without_replies(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match reply_len(&bytes[at..]) {
            Some(len) => at += len,
            None => {
                out.push(if bytes[at] == b'\n' { b'\r' } else { bytes[at] });
                at += 1;
            }
        }
    }
    out
}

/// The length of the reply that starts `rest`, or `None` when `rest` does not start with one.
fn reply_len(rest: &[u8]) -> Option<usize> {
    if rest.starts_with(b"\x1b[?") {
        let body = rest[3..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit() || **byte == b';')
            .count();
        return matches!(rest.get(3 + body), Some(b'c' | b'u')).then_some(4 + body);
    }
    if rest.starts_with(b"\x1b]11;") {
        return rest
            .iter()
            .enumerate()
            .skip(5)
            .find_map(|(at, byte)| match byte {
                0x07 => Some(at + 1),
                0x1b if rest.get(at + 1) == Some(&b'\\') => Some(at + 2),
                _ => None,
            });
    }
    None
}

/// Whether `answer` holds a DA1 reply, `ESC [ ? <digits and ;> c`.
fn has_device_attributes_reply(answer: &[u8]) -> bool {
    answer.windows(3).enumerate().any(|(start, window)| {
        window == b"\x1b[?"
            && answer[start + 3..]
                .iter()
                .find(|byte| !(byte.is_ascii_digit() || **byte == b';'))
                .is_some_and(|byte| *byte == b'c')
    })
}

/// Whether `answer` holds a kitty keyboard flags reply, `ESC [ ? <digits> u`.
fn has_kitty_flags_reply(answer: &[u8]) -> bool {
    answer.windows(3).enumerate().any(|(start, window)| {
        window == b"\x1b[?" && {
            let digits = answer[start + 3..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            digits > 0 && answer.get(start + 3 + digits) == Some(&b'u')
        }
    })
}

/// The background the OSC 11 answer in `reply` names, or `None` when there is no such answer or
/// its colour does not parse.
fn parse_background(reply: &str) -> Option<TerminalBackground> {
    let (_, rest) = reply.split_once("\x1b]11;")?;
    let value = rest.split(['\x07', '\x1b']).next()?;
    parse_colour(value).map(classify)
}

/// What a blocked run waits on: an approval prompt or an `ask` question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockedKind {
    Permission,
    Question,
}

const FOCUS_UNKNOWN: u8 = 0;
const FOCUS_HERE: u8 = 1;
const FOCUS_AWAY: u8 = 2;

/// The focus the terminal last reported through its `?1004` events.
static FOCUS: AtomicU8 = AtomicU8::new(FOCUS_UNKNOWN);

/// Records a focus report: `Some(true)` when the terminal gained the focus, `Some(false)` when it
/// lost it, and `None` when focus events go off, so the last report no longer counts.
pub fn set_focus(focused: Option<bool>) {
    let focus = match focused {
        None => FOCUS_UNKNOWN,
        Some(true) => FOCUS_HERE,
        Some(false) => FOCUS_AWAY,
    };
    FOCUS.store(focus, Ordering::SeqCst);
}

/// When and how the terminal is notified, from the `chat.notice*` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoticeRules {
    /// Whether a terminal that never reported its focus counts as unfocused.
    pub unknown_focus: bool,
    /// The least time a turn ran for its end to be told.
    pub min_turn: Duration,
    pub bell: bool,
    /// The most columns of the text shown after the title.
    pub max_cols: usize,
}

impl NoticeRules {
    /// Whether the user is in another window, as far as the terminal has said.
    fn away(&self) -> bool {
        match FOCUS.load(Ordering::SeqCst) {
            FOCUS_HERE => false,
            FOCUS_AWAY => true,
            _ => self.unknown_focus,
        }
    }
}

/// A turn that ended and has not been told yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledTurn {
    ran: Duration,
    /// The error the turn failed with, `None` after a reply.
    pub error: Option<String>,
}

/// The chat's run status, in OSC 7501 terms. `Blocked` and `Error` carry the message the terminal
/// shows; an empty message is omitted from the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramStatus {
    Idle,
    Working,
    Blocked { kind: BlockedKind, msg: String },
    Done,
    Error { msg: String },
    Clear,
}

const OSC_7501: &str = "\x1b]7501;";
const ST: &str = "\x1b\\";
/// The protocol's decoded `msg` limit, cut at a char boundary.
const MSG_MAX_BYTES: usize = 2048;

/// The full OSC 7501 sequence for `status`, `app=frank` included. `Clear` is the bare clear report.
pub fn encode_program_status(status: &ProgramStatus) -> String {
    let (state, kind, msg) = match status {
        ProgramStatus::Clear => return format!("{OSC_7501}state=clear{ST}"),
        ProgramStatus::Idle => ("idle", None, None),
        ProgramStatus::Working => ("working", None, None),
        ProgramStatus::Done => ("done", None, None),
        ProgramStatus::Blocked { kind, msg } => ("blocked", Some(*kind), Some(msg)),
        ProgramStatus::Error { msg } => ("error", None, Some(msg)),
    };
    let mut body = format!("state={state}");
    if let Some(kind) = kind {
        body.push_str(match kind {
            BlockedKind::Permission => ":kind=permission",
            BlockedKind::Question => ":kind=question",
        });
    }
    body.push_str(":app=frank");
    if let Some(msg) = msg
        .map(|msg| sanitize_msg(msg))
        .filter(|msg| !msg.is_empty())
    {
        body.push_str(":msg=");
        body.push_str(&base64_encode(msg.as_bytes()));
    }
    format!("{OSC_7501}{body}{ST}")
}

/// The OSC 9 notification `<title>: <text>`, with the bell after it when the rules ask for it. An
/// empty text leaves the title alone. `tmux` wraps the sequence so tmux hands it to its terminal.
fn encode_notice(title: Option<&str>, text: &str, rules: &NoticeRules, tmux: bool) -> String {
    let mut body = title.map(sanitize_msg).unwrap_or_default();
    if body.is_empty() {
        body.push_str("frank");
    }
    let text = truncate_plain(&sanitize_msg(text), rules.max_cols, "…");
    if !text.is_empty() {
        body.push_str(": ");
        body.push_str(&text);
    }
    // `OSC 9 ; <digit> ;` is a ConEmu command (4 is the progress bar), so a body never starts with a digit.
    let pad = if body.starts_with(|c: char| c.is_ascii_digit()) {
        " "
    } else {
        ""
    };
    let mut out = format!("\x1b]9;{pad}{body}{ST}");
    if tmux {
        out = format!("\x1bPtmux;{}{ST}", out.replace('\x1b', "\x1b\x1b"));
    }
    if rules.bell {
        out.push('\x07');
    }
    out
}

/// Writes the program status to the terminal, and holds the last report written so an identical
/// one is not written again. A status write is best effort: callers ignore its result. The same
/// reports drive the terminal notifications, which `set_notice` turns on.
pub struct ProgramStatusReporter {
    enabled: bool,
    reported: Option<String>,
    notice: Option<NoticeRules>,
    /// The chat title a notification opens with.
    title: Option<String>,
    /// When the running turn first reported `Working`.
    turn_since: Option<Instant>,
    settled: Option<SettledTurn>,
    /// What the chat waits on now, so one wait is told once however often it is reported.
    waiting: Option<(BlockedKind, String)>,
}

impl ProgramStatusReporter {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            reported: None,
            notice: None,
            title: None,
            turn_since: None,
            settled: None,
            waiting: None,
        }
    }

    /// Turns the notifications on with `rules`, or off with `None`.
    pub fn set_notice(&mut self, rules: Option<NoticeRules>) {
        self.notice = rules;
    }

    pub fn set_title(&mut self, title: Option<String>) {
        self.title = title;
    }

    /// The turn that ended since the last call, when it ran long enough and the user is away. Call
    /// it only while no turn runs: it also drops the start time a `!` command or a compaction left,
    /// since those report `Working` and no end.
    pub fn take_settled(&mut self) -> Option<SettledTurn> {
        self.turn_since = None;
        let settled = self.settled.take()?;
        let rules = self.notice?;
        (settled.ran >= rules.min_turn && rules.away()).then_some(settled)
    }

    /// Writes one notification with `text` after the title when the user is away.
    pub fn notify(&self, text: &str) {
        if let Some(rules) = self.notice.filter(NoticeRules::away) {
            let tmux = std::env::var_os("TMUX").is_some();
            let notice = encode_notice(self.title.as_deref(), text, &rules, tmux);
            sink::write_once(notice.into_bytes());
        }
    }

    /// Follows the reports: a wait is told as it starts, and a turn's end is kept for `take_settled`.
    fn track(&mut self, status: &ProgramStatus) {
        if !matches!(status, ProgramStatus::Blocked { .. }) {
            self.waiting = None;
        }
        match status {
            ProgramStatus::Working => {
                self.turn_since.get_or_insert_with(Instant::now);
            }
            ProgramStatus::Blocked { kind, msg } => self.start_wait(*kind, msg),
            ProgramStatus::Done => self.settle(None),
            ProgramStatus::Error { msg } => self.settle(Some(msg)),
            ProgramStatus::Idle | ProgramStatus::Clear => {
                self.turn_since = None;
                self.settled = None;
            }
        }
    }

    fn start_wait(&mut self, kind: BlockedKind, msg: &str) {
        let known = self
            .waiting
            .as_ref()
            .is_some_and(|(at, text)| *at == kind && text == msg);
        if known {
            return;
        }
        self.waiting = Some((kind, msg.to_owned()));
        match kind {
            BlockedKind::Permission => self.notify(&format!("permission {msg}")),
            BlockedKind::Question => self.notify(msg),
        }
    }

    /// Keeps the end of the running turn. The settled status is reported again on every key, so only
    /// the first report after `Working` counts. Turns that follow each other keep the longest time.
    fn settle(&mut self, error: Option<&String>) {
        if let Some(since) = self.turn_since.take() {
            let before = self.settled.take().map_or(Duration::ZERO, |turn| turn.ran);
            self.settled = Some(SettledTurn {
                ran: since.elapsed().max(before),
                error: error.cloned(),
            });
        }
    }

    /// Writes `status` to stdout, and only when stdout is a terminal.
    pub fn publish(&mut self, status: &ProgramStatus) -> io::Result<()> {
        if !io::stdout().is_terminal() {
            return Ok(());
        }
        self.track(status);
        if *status != ProgramStatus::Clear {
            return self.publish_to(status, &mut TtyOut::default());
        }
        // The quit-time clear is sent once, and `discard_backlog` would drop it as a `TtyOut` frame.
        let mut bytes = Vec::new();
        self.publish_to(status, &mut bytes)?;
        if !bytes.is_empty() {
            sink::write_once(bytes);
        }
        Ok(())
    }

    fn publish_to(&mut self, status: &ProgramStatus, out: &mut impl Write) -> io::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let next = encode_program_status(status);
        let clear = *status == ProgramStatus::Clear;
        if clear {
            if self.reported.is_none() {
                return Ok(());
            }
        } else if self.reported.as_deref() == Some(next.as_str()) {
            return Ok(());
        }
        out.write_all(next.as_bytes())?;
        out.flush()?;
        self.reported = if clear { None } else { Some(next) };
        Ok(())
    }
}

/// The message as one control-free line: each run of control characters and whitespace becomes one
/// space, the ends are trimmed, and the result is cut to `MSG_MAX_BYTES` at a char boundary.
fn sanitize_msg(msg: &str) -> String {
    let line = msg
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut cut = 0;
    for (at, c) in line.char_indices() {
        if at + c.len_utf8() > MSG_MAX_BYTES {
            break;
        }
        cut = at + c.len_utf8();
    }
    line[..cut].to_string()
}

/// Standard base64 with `=` padding.
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (at, byte)| {
            acc | (u32::from(*byte) << (16 - 8 * at))
        });
        for at in 0..4 {
            if at <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * at)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rgb {
    r: u8,
    g: u8,
    b: u8,
}

/// A colour value as a terminal sends it: `#rrggbb`, `#rrrrggggbbbb`, or `rgb:`/`rgba:` with
/// `/`-separated channels.
fn parse_colour(value: &str) -> Option<Rgb> {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        if !hex.is_ascii() || (hex.len() != 6 && hex.len() != 12) {
            return None;
        }
        let width = hex.len() / 3;
        return Some(Rgb {
            r: parse_channel(&hex[..width])?,
            g: parse_channel(&hex[width..2 * width])?,
            b: parse_channel(&hex[2 * width..])?,
        });
    }
    let lower = value.to_ascii_lowercase();
    let channels = lower
        .strip_prefix("rgba:")
        .or_else(|| lower.strip_prefix("rgb:"))
        .unwrap_or(lower.as_str());
    let mut parts = channels.split('/');
    let (red, green, blue) = (parts.next()?, parts.next()?, parts.next()?);
    Some(Rgb {
        r: parse_channel(red)?,
        g: parse_channel(green)?,
        b: parse_channel(blue)?,
    })
}

/// One channel of one to four hex digits, scaled to 0-255 the way the upstream TypeScript UI's `parseOscHexChannel` does.
fn parse_channel(hex: &str) -> Option<u8> {
    if hex.is_empty() || hex.len() > 4 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    let max = (1u32 << (4 * hex.len())) - 1;
    let scaled = (f64::from(value) / f64::from(max) * 255.0).round();
    Some(scaled as u8)
}

/// Dark when white text has at least the contrast black text has against `background`, as the upstream TypeScript UI's
/// `terminalAppearance` decides with no foreground reported.
fn classify(background: Rgb) -> TerminalBackground {
    let luminance = relative_luminance(background);
    let white = wcag_contrast(1.0, luminance);
    let black = wcag_contrast(0.0, luminance);
    if white >= black {
        TerminalBackground::Dark
    } else {
        TerminalBackground::Light
    }
}

/// WCAG 2 relative luminance, from the upstream TypeScript UI's `relativeLuminance`.
fn relative_luminance(rgb: Rgb) -> f64 {
    let linear = |channel: u8| {
        let value = f64::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(rgb.r) + 0.7152 * linear(rgb.g) + 0.0722 * linear(rgb.b)
}

/// WCAG 2 contrast ratio of two relative luminances.
fn wcag_contrast(first: f64, second: f64) -> f64 {
    (first.max(second) + 0.05) / (first.min(second) + 0.05)
}


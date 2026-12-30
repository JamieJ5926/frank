//! Terminal text measuring, wrapping, truncation, slicing, and `{name}` template fill.
//!
//! Port of the TypeScript utils module at commit `746d995`. Measures visible
//! terminal columns (ANSI escapes are zero width, tabs count three), wraps
//! ANSI-styled text while re-emitting active SGR/OSC 8 state on continuation
//! lines, truncates with ellipsis, and slices visible column ranges.

use std::cell::RefCell;
use std::collections::HashMap;

use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

/// Tab stop width used everywhere: the reference expands tabs to three columns.
pub const TAB_WIDTH: usize = 3;
/// Width cache bound copied from the reference (`WIDTH_CACHE_SIZE`).
const WIDTH_CACHE_SIZE: usize = 512;

thread_local! {
    static WIDTH_CACHE: RefCell<HashMap<Box<str>, usize>> = RefCell::new(HashMap::new());
}

/// Visible terminal columns of `s`. ANSI CSI/OSC/APC sequences are zero
/// width, tabs count [`TAB_WIDTH`]. Results for non-ASCII strings are cached
/// per thread (a thread-local map, not a process-wide lock).
#[must_use]
pub fn visible_width(s: &str) -> usize {
    if s.is_empty() {
        return 0;
    }
    if let Some(w) = ascii_visible_width(s) {
        return w;
    }
    if let Some(hit) = WIDTH_CACHE.with(|cache| cache.borrow().get(s).copied()) {
        return hit;
    }
    let expanded;
    let measured = if s.contains('\t') {
        expanded = s.replace('\t', "   ");
        expanded.as_str()
    } else {
        s
    };
    let mut width = 0usize;
    let mut rest = measured;
    while !rest.is_empty() {
        if let Some(len) = escape_len(rest) {
            rest = &rest[len..];
        } else {
            let g = rest.graphemes(true).next().expect("non-empty rest");
            width += grapheme_width(g);
            rest = &rest[g.len()..];
        }
    }
    WIDTH_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= WIDTH_CACHE_SIZE
            && let Some(key) = cache.keys().next().cloned()
        {
            cache.remove(&key);
        }
        cache.insert(s.to_string().into_boxed_str(), width);
    });
    width
}

/// Width of a printable-ASCII-plus-tabs-plus-ANSI string, or `None` when `s`
/// holds anything else. Matches `visible_width` for those strings.
fn ascii_visible_width(s: &str) -> Option<usize> {
    let mut width = 0usize;
    let mut rest = s;
    while !rest.is_empty() {
        let b = rest.as_bytes()[0];
        if (0x20..=0x7e).contains(&b) {
            width += 1;
            rest = &rest[1..];
        } else if b == b'\t' {
            width += TAB_WIDTH;
            rest = &rest[1..];
        } else if b == 0x1b {
            rest = &rest[escape_len(rest)?..];
        } else {
            return None;
        }
    }
    Some(width)
}

/// Length in bytes of the ANSI CSI/OSC/APC sequence at the start of `s`, or
/// `None` when `s` does not start with a recognized sequence.
fn escape_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&0x1b) || bytes.len() < 2 {
        return None;
    }
    match bytes[1] {
        b'[' => {
            for (j, &c) in bytes.iter().enumerate().skip(2) {
                // CSI ends at its final byte, 0x40..=0x7E (ECMA-48). Parameter
                // bytes are 0x30..=0x3F, so they never match this range.
                if (0x40..=0x7e).contains(&c) {
                    return Some(j + 1);
                }
            }
            None
        }
        b']' | b'_' => {
            let mut j = 2;
            while j < bytes.len() {
                // OSC/APC end at BEL or ST (ESC \).
                if bytes[j] == 0x07 {
                    return Some(j + 1);
                }
                if bytes[j] == 0x1b && bytes.get(j + 1) == Some(&b'\\') {
                    return Some(j + 2);
                }
                j += 1;
            }
            None
        }
        _ => None,
    }
}

/// Byte length of the escape sequence starting at byte `pos`, or 0.
fn escape_len_at(s: &str, pos: usize) -> usize {
    escape_len(&s[pos..]).unwrap_or(0)
}

/// The escape sequence at byte `pos`, or `None` when there is none.
#[must_use]
pub fn extract_ansi_code(s: &str, pos: usize) -> Option<&str> {
    let len = escape_len_at(s, pos);
    if len > 0 {
        Some(&s[pos..pos + len])
    } else {
        None
    }
}

/// Strip ANSI CSI/OSC/APC sequences, preserving visible text.
#[must_use]
pub fn strip_terminal_sequences(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while !rest.is_empty() {
        if let Some(len) = escape_len(rest) {
            rest = &rest[len..];
        } else {
            let c = rest.chars().next().expect("non-empty rest");
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// Normalize text for terminal output without changing logical content: Thai
/// and Lao AM vowels decompose to compatibility forms (same width, avoids
/// stale-cell artifacts), tabs expand inside plain text but stay byte-identical
/// inside escape sequences.
#[must_use]
pub fn normalize_terminal_output(s: &str) -> String {
    let needs_am = s.contains('\u{e33}') || s.contains('\u{eb3}');
    if !needs_am && !s.contains('\t') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 8);
    let mut rest = s;
    while !rest.is_empty() {
        if let Some(len) = escape_len(rest) {
            out.push_str(&rest[..len]);
            rest = &rest[len..];
            continue;
        }
        let c = rest.chars().next().expect("non-empty rest");
        match c {
            '\u{e33}' => out.push_str("\u{e4d}\u{e32}"),
            '\u{eb3}' => out.push_str("\u{ecd}\u{eb2}"),
            '\t' => out.push_str("   "),
            c => out.push(c),
        }
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// Split into ANSI-code and plain-text runs at char boundaries.
fn split_runs(s: &str) -> Vec<Run<'_>> {
    let mut runs = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        if let Some(len) = escape_len(rest) {
            runs.push(Run::Ansi(&rest[..len]));
            rest = &rest[len..];
        } else {
            let mut len = 0;
            while !rest[len..].is_empty() && escape_len(&rest[len..]).is_none() {
                let c = rest[len..].chars().next().expect("non-empty rest");
                len += c.len_utf8();
            }
            runs.push(Run::Text(&rest[..len]));
            rest = &rest[len..];
        }
    }
    runs
}

#[derive(Clone, Copy)]
enum Run<'a> {
    Ansi(&'a str),
    Text(&'a str),
}

/// Width of one grapheme cluster in terminal columns.
fn grapheme_width(g: &str) -> usize {
    if g == "\t" {
        return TAB_WIDTH;
    }
    if g.len() == 1 {
        let c = g.as_bytes()[0] as char;
        if (' '..='~').contains(&c) {
            return 1;
        }
        if c == '\t' {
            return TAB_WIDTH;
        }
    }
    // Spacing marks occupy cells even without a base character.
    if is_terminal_spacing_mark_str(g) {
        return g.chars().count();
    }
    // Zero-width clusters.
    if is_zero_width_str(g) {
        return 0;
    }
    // Isolated regional indicators render full-width while streaming.
    if let Some(c0) = g.chars().next()
        && ('\u{1f1e6}'..='\u{1f1ff}').contains(&c0)
    {
        return 2;
    }
    // Emoji check with the reference's pre-filter.
    if could_be_emoji(g) && is_rgi_emoji(g) {
        return 2;
    }
    let base: String = g
        .chars()
        .skip_while(|c| is_leading_nonprinting(*c))
        .collect();
    let Some(base_c) = base.chars().next() else {
        return 0;
    };
    let mut w = char_width(base_c);
    let mut follows_mark = false;
    for c in base.chars().skip(1) {
        if is_terminal_spacing_mark(c) {
            w += 1;
            follows_mark = false;
        } else if is_mark(c) {
            follows_mark = true;
        } else if !is_nonprinting(c) {
            if follows_mark || ('\u{ff00}'..='\u{ffef}').contains(&c) {
                w += char_width(c);
            } else if c == '\u{e33}' || c == '\u{eb3}' {
                w += 1;
            }
            follows_mark = false;
        }
    }
    w
}

fn char_width(c: char) -> usize {
    if c == '\t' {
        return TAB_WIDTH;
    }
    if c.is_control() {
        return 0;
    }
    // Chars unicode-width rates 0 that the reference measures at their EastAsianWidth.
    if is_eaw_one_wide_zero(c) {
        return 1;
    }
    UnicodeWidthChar::width(c).unwrap_or(0)
}

fn is_eaw_one_wide_zero(c: char) -> bool {
    matches!(
        c,
        '\u{ff9e}'
            | '\u{ff9f}'
            | '\u{1161}'..='\u{11ff}'
            | '\u{d7b0}'..='\u{d7c6}'
            | '\u{d7cb}'..='\u{d7fb}'
            | '\u{111c2}'..='\u{111c3}'
            | '\u{11a84}'..='\u{11a89}'
            | '\u{d4e}'
            | '\u{a8fa}'
            | '\u{1193f}'
            | '\u{11941}'
            | '\u{11a3a}'
            | '\u{11d46}'
            | '\u{11f02}'
    )
}

fn is_mark(c: char) -> bool {
    use GeneralCategory::{EnclosingMark, NonspacingMark, SpacingMark};
    matches!(
        c.general_category(),
        SpacingMark | NonspacingMark | EnclosingMark
    )
}

fn is_zero_class_char(c: char) -> bool {
    use GeneralCategory::Format;
    c.is_control() || is_mark(c) || c.general_category() == Format
}

fn is_zero_width_str(g: &str) -> bool {
    let mut chars = g.chars();
    match chars.next() {
        None => true,
        Some(first) => is_zero_class_char(first) && chars.all(is_zero_class_char),
    }
}

fn is_nonprinting(c: char) -> bool {
    is_zero_class_char(c) || c.general_category() == GeneralCategory::Format
}

fn is_leading_nonprinting(c: char) -> bool {
    is_nonprinting(c)
}

fn is_terminal_spacing_mark(c: char) -> bool {
    if c == '\u{1734}' || c == '\u{302e}' || c == '\u{302f}' {
        return false;
    }
    c.general_category() == GeneralCategory::SpacingMark
        || matches!(
            c,
            '\u{065f}' | '\u{0f7f}' | '\u{102b}' | '\u{102c}' | '\u{1031}' | '\u{1033}'..='\u{1035}' | '\u{1038}' | '\u{103a}'..='\u{103e}'
        )
}

fn is_terminal_spacing_mark_str(g: &str) -> bool {
    !g.is_empty() && g.chars().all(is_terminal_spacing_mark)
}

/// Fast heuristic from the reference: only clusters that could be emoji pay for the RGI
/// test.
fn could_be_emoji(segment: &str) -> bool {
    match segment.chars().next() {
        None => false,
        Some(cp) => {
            (0x1f000..=0x1fbff).contains(&(cp as u32))
                || (0x2300..=0x23ff).contains(&(cp as u32))
                || (0x2600..=0x27bf).contains(&(cp as u32))
                || (0x2b50..=0x2b55).contains(&(cp as u32))
                || segment.contains('\u{fe0f}')
                || segment.chars().count() > 2
        }
    }
}

/// Whether the whole cluster is an RGI emoji sequence per the reference's
/// `\p{RGI_Emoji}` test: single Emoji=Yes codepoints, keycaps, ZWJ families,
/// skin-tone modifiers, flag pairs. Bare text-presentation symbols fall
/// through to their East Asian Width (usually 1).
fn is_rgi_emoji(g: &str) -> bool {
    fn is_skin_tone(c: char) -> bool {
        ('\u{1f3fb}'..='\u{1f3ff}').contains(&c)
    }
    fn is_keycap_base(c: char) -> bool {
        c.is_ascii_digit() || c == '#' || c == '*'
    }
    if g.contains('\u{200d}') {
        return g.split('\u{200d}').all(|part| {
            part.chars().find(|c| !c.is_control()).is_some_and(|base| {
                is_emoji_presentation(base) || is_keycap_base(base) || is_skin_tone(base)
            })
        });
    }
    if g.contains('\u{fe0f}') {
        // VS16 selects emoji presentation for an Emoji=Yes base or keycap
        // base; other bases (☀ ☂ ☃ ☄ ☘ ☝ ✌ ✍ ⌨ ⏏) stay text presentation.
        return match g.chars().next() {
            Some(first) => is_emoji_presentation(first) || is_keycap_base(first),
            None => false,
        };
    }
    let mut chars = g.chars();
    match chars.next() {
        Some(first) => {
            is_emoji_presentation(first) && chars.all(|c| is_skin_tone(c) || c.is_control())
        }
        None => false,
    }
}

/// Single-codepoint RGI emoji: Emoji_Presentation=Yes. Exhaustive table over
/// the Basic Multilingual Plane plus the pictograph blocks.
fn is_emoji_presentation(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x231A..=0x231B
            | 0x2328
            | 0x23CF
            | 0x23E9..=0x23F0
            | 0x23F3
            | 0x23F8..=0x23FA
            | 0x24C2
            | 0x25AA..=0x25AB
            | 0x25B6
            | 0x25C0
            | 0x25FB..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2702
            | 0x2705
            | 0x2708..=0x270B
            | 0x2712
            | 0x2714
            | 0x2716
            | 0x271D
            | 0x2721
            | 0x2728
            | 0x2733..=0x2734
            | 0x2744
            | 0x2747
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27A1
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F200..=0x1F201
            | 0x1F210..=0x1F23B
            | 0x1F240..=0x1F248
            | 0x1F250..=0x1F251
    ) || (0x1F300..=0x1FAFF).contains(&cp)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Osc8Terminator {
    Bel,
    St,
}

impl Osc8Terminator {
    fn as_str(self) -> &'static str {
        match self {
            Osc8Terminator::Bel => "\x07",
            Osc8Terminator::St => "\x1b\\",
        }
    }
}

#[derive(Clone)]
struct ActiveHyperlink {
    params: String,
    url: String,
    terminator: Osc8Terminator,
}

fn parse_osc8_hyperlink(code: &str) -> Option<Option<ActiveHyperlink>> {
    if !code.starts_with("\x1b]8;") {
        return None;
    }
    let terminator = if code.ends_with('\x07') {
        Osc8Terminator::Bel
    } else if code.ends_with("\x1b\\") {
        Osc8Terminator::St
    } else {
        return None;
    };
    let body = &code[4..code.len() - terminator.as_str().len()];
    let sep = body.find(';')?;
    let params = body[..sep].to_string();
    let url = body[sep + 1..].to_string();
    if url.is_empty() {
        return Some(None);
    }
    Some(Some(ActiveHyperlink {
        params,
        url,
        terminator,
    }))
}

fn format_osc8_open(link: &ActiveHyperlink) -> String {
    format!(
        "\x1b]8;{};{}{}",
        link.params,
        link.url,
        link.terminator.as_str()
    )
}

fn format_osc8_close(terminator: Osc8Terminator) -> String {
    format!("\x1b]8;;{}", terminator.as_str())
}

fn active_osc8_close(prefix: &str) -> String {
    if !prefix.contains("\x1b]8;") {
        return String::new();
    }
    let mut active: Option<ActiveHyperlink> = None;
    for run in split_runs(prefix) {
        if let Run::Ansi(code) = run
            && let Some(link) = parse_osc8_hyperlink(code)
        {
            active = link;
        }
    }
    active
        .map(|l| format_osc8_close(l.terminator))
        .unwrap_or_default()
}

/// Tracks active SGR attributes and the OSC 8 hyperlink so styling carries
/// across wrapped lines.
#[derive(Clone, Default)]
struct AnsiCodeTracker {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    blink: bool,
    inverse: bool,
    hidden: bool,
    strikethrough: bool,
    fg: Option<String>,
    bg: Option<String>,
    hyperlink: Option<ActiveHyperlink>,
}

impl AnsiCodeTracker {
    fn process(&mut self, code: &str) {
        if let Some(link) = parse_osc8_hyperlink(code) {
            self.hyperlink = link;
            return;
        }
        if !code.ends_with('m') || !code.starts_with("\x1b[") {
            return;
        }
        let params = &code[2..code.len() - 1];
        if params.is_empty() || params == "0" {
            self.reset();
            return;
        }
        let parts: Vec<&str> = params.split(';').collect();
        let mut i = 0;
        while i < parts.len() {
            let code_num: i32 = parts[i].parse().unwrap_or(-1);
            if code_num == 38 || code_num == 48 {
                let is_fg = code_num == 38;
                if parts.get(i + 1) == Some(&"5") && i + 2 < parts.len() {
                    let color = format!("{};5;{}", parts[i], parts[i + 2]);
                    if is_fg {
                        self.fg = Some(color)
                    } else {
                        self.bg = Some(color)
                    }
                    i += 3;
                    continue;
                }
                if parts.get(i + 1) == Some(&"2") && i + 4 < parts.len() {
                    let color = format!(
                        "{};2;{};{};{}",
                        parts[i],
                        parts[i + 2],
                        parts[i + 3],
                        parts[i + 4]
                    );
                    if is_fg {
                        self.fg = Some(color)
                    } else {
                        self.bg = Some(color)
                    }
                    i += 5;
                    continue;
                }
            }
            match code_num {
                0 => self.reset(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                5 => self.blink = true,
                7 => self.inverse = true,
                8 => self.hidden = true,
                9 => self.strikethrough = true,
                21 => self.bold = false,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                25 => self.blink = false,
                27 => self.inverse = false,
                28 => self.hidden = false,
                29 => self.strikethrough = false,
                39 => self.fg = None,
                49 => self.bg = None,
                30..=37 | 90..=97 => self.fg = Some(code_num.to_string()),
                40..=47 | 100..=107 => self.bg = Some(code_num.to_string()),
                _ => {}
            }
            i += 1;
        }
    }

    fn reset(&mut self) {
        self.bold = false;
        self.dim = false;
        self.italic = false;
        self.underline = false;
        self.blink = false;
        self.inverse = false;
        self.hidden = false;
        self.strikethrough = false;
        self.fg = None;
        self.bg = None;
    }

    fn active_codes(&self) -> String {
        let mut codes: Vec<&str> = Vec::new();
        if self.bold {
            codes.push("1");
        }
        if self.dim {
            codes.push("2");
        }
        if self.italic {
            codes.push("3");
        }
        if self.underline {
            codes.push("4");
        }
        if self.blink {
            codes.push("5");
        }
        if self.inverse {
            codes.push("7");
        }
        if self.hidden {
            codes.push("8");
        }
        if self.strikethrough {
            codes.push("9");
        }
        let mut out = String::new();
        if !codes.is_empty() || self.fg.is_some() || self.bg.is_some() {
            let mut all = codes;
            if let Some(fg) = &self.fg {
                all.push(fg);
            }
            if let Some(bg) = &self.bg {
                all.push(bg);
            }
            out.push_str(&format!("\x1b[{}m", all.join(";")));
        }
        if let Some(link) = &self.hyperlink {
            out.push_str(&format_osc8_open(link));
        }
        out
    }

    fn line_end_reset(&self) -> String {
        let mut out = String::new();
        if self.underline {
            out.push_str("\x1b[24m");
        }
        if let Some(link) = &self.hyperlink {
            out.push_str(&format_osc8_close(link.terminator));
        }
        out
    }
}

fn update_tracker_from_text(text: &str, tracker: &mut AnsiCodeTracker) {
    for run in split_runs(text) {
        if let Run::Ansi(code) = run {
            tracker.process(code);
        }
    }
}

/// Whether a CJK break character: Script_Extensions contains Han, Hiragana,
/// Katakana, Hangul, or Bopomofo, exactly like the reference's `cjkBreakRegex`.
#[must_use]
pub fn is_cjk_break_char(c: char) -> bool {
    use unicode_script::{Script, ScriptExtension};
    let ext: ScriptExtension = c.into();
    // Common (Zyyy) and Inherited (Zinh) intersect everything per the crate,
    // but the reference's regex only matches the five listed scripts.
    if ext.is_common() || ext.is_inherited() {
        return false;
    }
    ext.contains_script(Script::Han)
        || ext.contains_script(Script::Hiragana)
        || ext.contains_script(Script::Katakana)
        || ext.contains_script(Script::Hangul)
        || ext.contains_script(Script::Bopomofo)
}

/// Whitespace per the reference's `/\s/` test: Unicode White_Space except NEL counts no
/// and BOM counts yes.
#[must_use]
pub fn is_whitespace_char(c: char) -> bool {
    c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace())
}

/// ASCII punctuation the reference treats as word boundaries inside word-like segments.
pub const PUNCTUATION_CHARS: &str = "(){}[]<>.,;:'\"!?+-=*/\\|&%^$#@~`";

/// Split text into word/space tokens keeping ANSI codes attached to the next
/// visible char, like the reference's `splitIntoTokensWithAnsi`.
fn split_into_tokens_with_ansi(text: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut pending = String::new();
    let mut current_kind: Option<bool> = None; // true = word, false = space

    fn flush(current: &mut String, current_kind: &mut Option<bool>, tokens: &mut Vec<String>) {
        if !current.is_empty() {
            tokens.push(std::mem::take(current));
            *current_kind = None;
        }
    }

    for run in split_runs(text) {
        match run {
            Run::Ansi(code) => pending.push_str(code),
            Run::Text(chunk) => {
                if chunk.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
                    for b in chunk.bytes() {
                        let ch = b as char;
                        let kind = ch != ' ';
                        if !current.is_empty() && current_kind != Some(kind) {
                            flush(&mut current, &mut current_kind, &mut tokens);
                        }
                        if !pending.is_empty() {
                            current.push_str(&pending);
                            pending.clear();
                        }
                        current_kind = Some(kind);
                        current.push(ch);
                    }
                    continue;
                }
                for segment in chunk.graphemes(true) {
                    let is_space = segment == " ";
                    if !is_space && !segment.is_empty() && segment.chars().any(is_cjk_break_char) {
                        flush(&mut current, &mut current_kind, &mut tokens);
                        tokens.push(format!("{pending}{segment}"));
                        pending.clear();
                        continue;
                    }
                    let kind = !is_space;
                    if !current.is_empty() && current_kind != Some(kind) {
                        flush(&mut current, &mut current_kind, &mut tokens);
                    }
                    if !pending.is_empty() {
                        current.push_str(&pending);
                        pending.clear();
                    }
                    current_kind = Some(kind);
                    current.push_str(segment);
                }
            }
        }
    }
    if !pending.is_empty() {
        if !current.is_empty() {
            current.push_str(&pending);
        } else if let Some(last) = tokens.last_mut() {
            last.push_str(&pending);
        } else {
            current.push_str(&pending);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Wrap text with ANSI codes preserved. Word-wraps without padding; every
/// line is at most `width` columns and active SGR/OSC 8 state re-opens on
/// continuation lines.
#[must_use]
pub fn wrap_text_with_ansi(text: &str, width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut result: Vec<String> = Vec::new();
    let mut tracker = AnsiCodeTracker::default();
    let mut first = true;
    // Split on LF, CR, CRLF like the reference's /\r\n|\r|\n/.
    let mut lines: Vec<&str> = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            lines.push(&text[start..i]);
            i += 2;
            start = i;
        } else if bytes[i] == b'\r' || bytes[i] == b'\n' {
            lines.push(&text[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    lines.push(&text[start..]);
    for input_line in lines {
        let prefix = if first {
            String::new()
        } else {
            tracker.active_codes()
        };
        first = false;
        let wrapped = wrap_single_line(&format!("{prefix}{input_line}"), width);
        result.extend(wrapped);
        update_tracker_from_text(input_line, &mut tracker);
    }
    if result.is_empty() {
        vec![String::new()]
    } else {
        result
    }
}

fn wrap_single_line(line: &str, width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    if visible_width(line) <= width {
        return vec![line.to_string()];
    }
    let mut wrapped: Vec<String> = Vec::new();
    let mut tracker = AnsiCodeTracker::default();
    let tokens = split_into_tokens_with_ansi(line);
    let mut current = String::new();
    let mut current_len = 0usize;
    for token in &tokens {
        let token_len = visible_width(token);
        let is_whitespace = token.chars().all(is_whitespace_char);
        if token_len > width && !is_whitespace {
            if !current.is_empty() {
                let reset = tracker.line_end_reset();
                if !reset.is_empty() {
                    current.push_str(&reset);
                }
                wrapped.push(std::mem::take(&mut current));
                current_len = 0;
            }
            let broken = break_long_word(token, width, &mut tracker);
            for (idx, piece) in broken.iter().enumerate() {
                if idx + 1 < broken.len() {
                    wrapped.push(piece.clone());
                } else {
                    current = piece.clone();
                    current_len = visible_width(&current);
                }
            }
            continue;
        }
        if current_len + token_len > width && current_len > 0 {
            let mut line_to_wrap = current.trim_end().to_string();
            let reset = tracker.line_end_reset();
            if !reset.is_empty() {
                line_to_wrap.push_str(&reset);
            }
            wrapped.push(line_to_wrap);
            if is_whitespace {
                current = tracker.active_codes();
                current_len = 0;
            } else {
                current = format!("{}{}", tracker.active_codes(), token);
                current_len = token_len;
            }
        } else {
            current.push_str(token);
            current_len += token_len;
        }
        update_tracker_from_text(token, &mut tracker);
    }
    if !current.is_empty() {
        wrapped.push(current);
    }
    if wrapped.is_empty() {
        return vec![String::new()];
    }
    for line in wrapped.iter_mut() {
        *line = line.trim_end().to_string();
    }
    wrapped
}

fn break_long_word(word: &str, width: usize, tracker: &mut AnsiCodeTracker) -> Vec<String> {
    enum Seg<'a> {
        Ansi(&'a str),
        Grapheme(&'a str),
    }
    let mut segments: Vec<Seg<'_>> = Vec::new();
    for run in split_runs(word) {
        match run {
            Run::Ansi(code) => segments.push(Seg::Ansi(code)),
            Run::Text(text) => {
                for g in text.graphemes(true) {
                    segments.push(Seg::Grapheme(g));
                }
            }
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = tracker.active_codes();
    let mut current_width = 0usize;
    let mut i = 0;
    while i < segments.len() {
        match segments[i] {
            Seg::Ansi(code) => {
                // An unclassifiable lone ESC cannot advance the break loop,
                // so emit it and move on like the reference's defensive handling.
                current.push_str(code);
                tracker.process(code);
                i += 1;
            }
            Seg::Grapheme(g) => {
                let w = visible_width(g);
                if w == 0 {
                    current.push_str(g);
                    i += 1;
                    continue;
                }
                if current_width + w > width {
                    let reset = tracker.line_end_reset();
                    if !reset.is_empty() {
                        current.push_str(&reset);
                    }
                    lines.push(std::mem::take(&mut current));
                    current = tracker.active_codes();
                    current_width = 0;
                }
                current.push_str(g);
                current_width += w;
                i += 1;
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

fn truncate_fragment_to_width(text: &str, max_width: usize) -> (String, usize) {
    if max_width == 0 || text.is_empty() {
        return (String::new(), 0);
    }
    if text.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        let clipped = text[..text.len().min(max_width)].to_string();
        let w = clipped.len();
        return (clipped, w);
    }
    let has_ansi = text.contains('\x1b');
    let has_tabs = text.contains('\t');
    if !has_ansi && !has_tabs {
        let mut out = String::new();
        let mut width = 0;
        for g in text.graphemes(true) {
            let w = grapheme_width(g);
            if width + w > max_width {
                break;
            }
            out.push_str(g);
            width += w;
        }
        return (out, width);
    }
    let mut out = String::new();
    let mut width = 0;
    let mut rest = text;
    let mut pending = String::new();
    while !rest.is_empty() {
        if let Some(code) = extract_ansi_code(rest, 0) {
            pending.push_str(code);
            rest = &rest[code.len()..];
            continue;
        }
        if rest.starts_with('\t') {
            if width + TAB_WIDTH > max_width {
                break;
            }
            if !pending.is_empty() {
                out.push_str(&pending);
                pending.clear();
            }
            out.push('\t');
            width += TAB_WIDTH;
            rest = &rest[1..];
            continue;
        }
        // A rejected ESC (lone ESC, unknown sequence) is ordinary text like
        // the reference's char scan; consume one char past it to guarantee progress.
        let mut end = 0;
        while !rest[end..].is_empty()
            && !rest[end..].starts_with('\t')
            && (!rest[end..].starts_with('\x1b') || escape_len(&rest[end..]).is_none())
        {
            let c = rest[end..].chars().next().expect("non-empty rest");
            end += c.len_utf8();
        }
        let chunk = &rest[..end];
        for g in chunk.graphemes(true) {
            let w = grapheme_width(g);
            if width + w > max_width {
                return (out, width);
            }
            if !pending.is_empty() {
                out.push_str(&pending);
                pending.clear();
            }
            out.push_str(g);
            width += w;
        }
        rest = &rest[end..];
    }
    (out, width)
}

fn finalize_truncated_result(
    prefix: &str,
    prefix_width: usize,
    ellipsis: &str,
    ellipsis_width: usize,
    max_width: usize,
    pad: bool,
) -> String {
    let close = active_osc8_close(prefix);
    let result = if ellipsis.is_empty() {
        format!("{prefix}{close}\x1b[0m")
    } else {
        format!("{prefix}{close}\x1b[0m{ellipsis}\x1b[0m")
    };
    if pad {
        let visible = prefix_width + ellipsis_width;
        format!("{result}{}", " ".repeat(max_width.saturating_sub(visible)))
    } else {
        result
    }
}

/// Truncate text to at most `max_width` visible columns, appending `ellipsis`
/// when content was cut. ANSI state resets before and after the ellipsis;
/// `pad` pads the result to exactly `max_width`.
#[must_use]
pub fn truncate_to_width(text: &str, max_width: usize, ellipsis: &str, pad: bool) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.is_empty() {
        return if pad {
            " ".repeat(max_width)
        } else {
            String::new()
        };
    }
    let ellipsis_width = visible_width(ellipsis);
    if ellipsis_width >= max_width {
        let text_width = visible_width(text);
        if text_width <= max_width {
            return if pad {
                format!("{text}{}", " ".repeat(max_width - text_width))
            } else {
                text.to_string()
            };
        }
        let (clipped, clipped_width) = truncate_fragment_to_width(ellipsis, max_width);
        if clipped_width == 0 {
            return if pad {
                " ".repeat(max_width)
            } else {
                String::new()
            };
        }
        return finalize_truncated_result("", 0, &clipped, clipped_width, max_width, pad);
    }
    if text.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        if text.len() <= max_width {
            return if pad {
                format!("{text}{}", " ".repeat(max_width - text.len()))
            } else {
                text.to_string()
            };
        }
        let target = max_width - ellipsis_width;
        return finalize_truncated_result(
            &text[..target],
            target,
            ellipsis,
            ellipsis_width,
            max_width,
            pad,
        );
    }
    let target = max_width - ellipsis_width;
    let mut kept = String::new();
    let mut pending = String::new();
    let mut kept_width = 0usize;
    let mut visible_so_far = 0usize;
    let mut contiguous = true;
    let mut overflowed = false;
    let has_ansi = text.contains('\x1b');
    let has_tabs = text.contains('\t');
    if !has_ansi && !has_tabs {
        for g in text.graphemes(true) {
            let w = grapheme_width(g);
            if contiguous && kept_width + w <= target {
                kept.push_str(g);
                kept_width += w;
            } else {
                contiguous = false;
            }
            visible_so_far += w;
            if visible_so_far > max_width {
                overflowed = true;
                break;
            }
        }
        if !overflowed {
            return if pad {
                format!("{text}{}", " ".repeat(max_width - visible_so_far))
            } else {
                text.to_string()
            };
        }
    } else {
        let mut rest = text;
        while !rest.is_empty() {
            if let Some(code) = extract_ansi_code(rest, 0) {
                pending.push_str(code);
                rest = &rest[code.len()..];
                continue;
            }
            if rest.starts_with('\t') {
                if contiguous && kept_width + TAB_WIDTH <= target {
                    if !pending.is_empty() {
                        kept.push_str(&pending);
                        pending.clear();
                    }
                    kept.push('\t');
                    kept_width += TAB_WIDTH;
                } else {
                    contiguous = false;
                    pending.clear();
                }
                visible_so_far += TAB_WIDTH;
                if visible_so_far > max_width {
                    overflowed = true;
                    break;
                }
                rest = &rest[1..];
                continue;
            }
            let mut end = 0;
            while !rest[end..].is_empty()
                && !rest[end..].starts_with('\t')
                && (!rest[end..].starts_with('\x1b') || escape_len(&rest[end..]).is_none())
            {
                let c = rest[end..].chars().next().expect("non-empty rest");
                end += c.len_utf8();
            }
            let chunk = &rest[..end];
            for g in chunk.graphemes(true) {
                let w = grapheme_width(g);
                if contiguous && kept_width + w <= target {
                    if !pending.is_empty() {
                        kept.push_str(&pending);
                        pending.clear();
                    }
                    kept.push_str(g);
                    kept_width += w;
                } else {
                    contiguous = false;
                    pending.clear();
                }
                visible_so_far += w;
                if visible_so_far > max_width {
                    overflowed = true;
                    break;
                }
            }
            if overflowed {
                break;
            }
            rest = &rest[end..];
        }
        if !overflowed && rest.is_empty() {
            return if pad {
                format!(
                    "{text}{}",
                    " ".repeat(max_width.saturating_sub(visible_so_far))
                )
            } else {
                text.to_string()
            };
        }
    }
    finalize_truncated_result(&kept, kept_width, ellipsis, ellipsis_width, max_width, pad)
}

/// Truncate plain text (no escape sequences) to at most `max_width` columns, ending in `ellipsis`
/// when it was cut. Unlike `truncate_to_width` it adds no escape bytes, so a ratatui span can
/// hold the result: a span draws an ESC byte as a literal `[` cell.
#[must_use]
pub fn truncate_plain(text: &str, max_width: usize, ellipsis: &str) -> String {
    if visible_width(text) <= max_width {
        return text.to_owned();
    }
    let room = max_width.saturating_sub(visible_width(ellipsis));
    let mut out = String::new();
    let mut width = 0;
    for g in text.graphemes(true) {
        let w = grapheme_width(g);
        if width + w > room {
            break;
        }
        out.push_str(g);
        width += w;
    }
    if visible_width(ellipsis) <= max_width {
        out.push_str(ellipsis);
    }
    out
}

/// Truncate plain text (no escape sequences) to at most `max_width` columns, cutting out its
/// middle and writing `ellipsis` in the gap, so both the start and the end stay visible. An odd
/// spare column goes to the head. Like `truncate_plain` it adds no escape bytes.
#[must_use]
pub fn truncate_middle_plain(text: &str, max_width: usize, ellipsis: &str) -> String {
    if visible_width(text) <= max_width {
        return text.to_owned();
    }
    let ellipsis_width = visible_width(ellipsis);
    if max_width <= ellipsis_width {
        return truncate_plain(text, max_width, ellipsis);
    }
    let room = max_width - ellipsis_width;
    let head_room = room - room / 2;
    let tail_room = room / 2;
    let mut head_end = 0;
    let mut head_width = 0;
    for g in text.graphemes(true) {
        let w = grapheme_width(g);
        if head_width + w > head_room {
            break;
        }
        head_width += w;
        head_end += g.len();
    }
    let mut tail_start = text.len();
    let mut tail_width = 0;
    for g in text.graphemes(true).rev() {
        let w = grapheme_width(g);
        if tail_width + w > tail_room {
            break;
        }
        tail_width += w;
        tail_start -= g.len();
    }
    let mut out = text[..head_end].to_owned();
    out.push_str(ellipsis);
    out.push_str(&text[tail_start..]);
    out
}

/// Replaces each `{name}` in `template` with its value. One pass, so a value that itself holds
/// `{...}` is not filled again. A mark with no argument stays as written.
pub fn fill_template(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let filled = after.find('}').and_then(|close| {
            let name = &after[..close];
            args.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (close, *value))
        });
        match filled {
            Some((close, value)) => {
                out.push_str(value);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}


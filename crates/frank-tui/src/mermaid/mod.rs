//! Mermaid → Unicode renderer.
//!
//! Supported diagram types (output is pinned by `fixtures/mermaid.json`):
//!
//! - Flowcharts (`graph TD` / `flowchart LR`) and state diagrams
//!   (`stateDiagram-v2`): Sugiyama-style layering onto a grid with A* edge
//!   routing ([`flowchart`]).
//! - Sequence diagrams: column-based timeline layout ([`sequence`]).
//! - Class diagrams: level-based UML layout ([`class`]).
//! - ER diagrams: grid layout with crow's-foot notation ([`er`]).
//! - XY charts: bar/line plots ([`xychart`]).
//! - Pie charts: one text row per slice ([`pie`]).
//!
//! # Example
//! ```ignore
//! let art = frank_tui::mermaid::render("graph LR\n  A --> B", &RenderOptions::default())?;
//! ```

pub mod ansi;
pub mod canvas;
pub mod class;
pub mod er;
pub mod flowchart;
pub mod lex;
pub mod pie;
pub mod sequence;
pub mod text;
pub mod xychart;

use std::borrow::Cow;

pub use flowchart::Direction;

/// The direction the flowchart header of `text` names, read past the front matter, comments and
/// directives in front of it. `None` when the header is not a flowchart header.
pub fn header_direction(text: &str) -> Option<Direction> {
    flowchart::parser::header_direction(split_prelude(text).1)
}

/// Diagram source that cannot be rendered (empty input, unknown header).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError(pub String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

/// Rendering options; `Default` matches the TypeScript renderer's defaults.
#[derive(Clone, Debug)]
pub struct RenderOptions {
    /// Horizontal spacing between nodes.
    pub padding_x: i32,
    /// Vertical spacing between nodes.
    pub padding_y: i32,
    /// Padding inside node boxes.
    pub box_border_padding: i32,
    /// Force the layout direction of flowcharts and state diagrams,
    /// overriding the direction in the source. Other diagram types ignore it.
    pub direction: Option<Direction>,
    /// Most edges a flowchart may have. Past it `render` refuses the diagram.
    pub max_edges: usize,
    /// Most cells (columns times rows) a flowchart's layout may take. Past it `render` refuses the diagram.
    pub max_canvas_cells: usize,
    /// Deepest `subgraph` nesting a flowchart may have. Past it `render` refuses the diagram.
    pub max_subgraph_depth: usize,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            padding_x: 5,
            padding_y: 5,
            box_border_padding: 1,
            direction: None,
            max_edges: 1000,
            max_canvas_cells: 250_000,
            max_subgraph_depth: 100,
        }
    }
}

/// Diagram type, detected from the header line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagramKind {
    Flowchart,
    Sequence,
    Class,
    Er,
    XyChart,
    Pie,
}

/// Split `text` into its front matter and the diagram, which starts at the first statement: past
/// blank lines, a `---` front matter block that opens the source, `%%` comments and `%%{ … }%%`
/// directives of one or more lines. A front matter block that never closes is left in place.
fn split_prelude(text: &str) -> (&str, &str) {
    // Every line is a subslice of `text`, so this is its byte offset.
    let offset = |line: &str| line.as_ptr() as usize - text.as_ptr() as usize;
    let mut lines = text.split('\n').map(str::trim);
    let mut header = lines.find(|line| !line.is_empty());
    let mut front_matter = "";
    if let Some(open) = header.filter(|line| *line == "---") {
        let mut ahead = lines.clone();
        if let Some(close) = ahead.find(|line| *line == "---") {
            front_matter = &text[offset(open) + open.len()..offset(close)];
            lines = ahead;
            header = lines.next();
        }
    }
    while let Some(line) = header.filter(|line| line.is_empty() || line.starts_with("%%")) {
        skip_directive(line, &mut lines);
        header = lines.next();
    }
    (
        front_matter,
        header.map_or("", |line| &text[offset(line)..]),
    )
}

/// When `line` opens a `%%{ … }%%` directive that closes further down, step `lines` (trimmed) past
/// it. A `%%{` that does not close before the next `%%{` or diagram header is a one-line comment.
fn skip_directive<'a>(line: &str, lines: &mut (impl Iterator<Item = &'a str> + Clone)) {
    if !line.starts_with("%%{") || line.ends_with("}%%") {
        return;
    }
    let mut ahead = lines.clone();
    if ahead
        .find(|next| next.starts_with("%%{") || next.ends_with("}%%") || is_header(next))
        .is_some_and(|next| !next.starts_with("%%{") && !is_header(next))
    {
        *lines = ahead;
    }
}

/// Whether the trimmed `line` starts a diagram. A directive key such as `pie: {` does not.
fn is_header(line: &str) -> bool {
    let mut words = line.split_whitespace();
    let first = words.next().unwrap_or("");
    let key = words.next().is_some_and(|next| next.starts_with(':'));
    !key && ([
        "sequenceDiagram",
        "classDiagram",
        "erDiagram",
        "stateDiagram",
        "stateDiagram-v2",
        "xychart",
        "xychart-beta",
        "pie",
    ]
    .iter()
    .any(|word| first.eq_ignore_ascii_case(word))
        || flowchart::parser::header_direction(line).is_some())
}

/// The top-level `title:` of a front matter block: without its quotes or a trailing `#` comment,
/// and with the indented lines of a `|` or `>` block joined by spaces.
fn front_matter_title(front_matter: &str) -> Option<Cow<'_, str>> {
    let mut lines = front_matter.lines();
    let value = lines.find_map(|line| line.strip_prefix("title:"))?;
    let title = if let Some(quoted) = unquote(value.trim()) {
        Cow::Borrowed(quoted)
    } else {
        // A `#` starts a comment only after a space or tab, so `C#` keeps it.
        let plain = value
            .match_indices('#')
            .find(|&(at, _)| value[..at].ends_with([' ', '\t']))
            .map_or(value, |(at, _)| &value[..at])
            .trim();
        let block = plain.strip_prefix(['|', '>']).is_some_and(|indicators| {
            indicators
                .chars()
                .all(|c| matches!(c, '+' | '-' | '1'..='9'))
        });
        if block {
            let text: Vec<&str> = lines
                .take_while(|line| line.starts_with([' ', '\t']) || line.is_empty())
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            Cow::Owned(text.join(" "))
        } else {
            Cow::Borrowed(plain)
        }
    };
    (!title.is_empty()).then_some(title)
}

/// The text between the quotes of a quoted `value`, which a comment may follow.
fn unquote(value: &str) -> Option<&str> {
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let rest = &value[1..];
    let mut chars = rest.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if quote == '"' && c == '\\' {
            chars.next();
        } else if c == quote {
            if quote == '\'' && chars.next_if(|&(_, next)| next == quote).is_some() {
                continue;
            }
            let after = &rest[at + 1..];
            if after.starts_with([' ', '\t']) && after.trim_start().starts_with('#') {
                return Some(&rest[..at]);
            }
            break;
        }
    }
    rest.strip_suffix(quote)
}

/// Detect the diagram type from the first statement of the source, past any front matter, comments
/// and directives. Anything unrecognized is treated as a flowchart (which also covers state
/// diagrams).
pub fn detect_diagram_kind(text: &str) -> DiagramKind {
    let first = split_prelude(text)
        .1
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let starts_with_word = |prefix: &str| {
        first
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.chars().next().is_none_or(|c| !word_char(c)))
    };
    if starts_with_word("xychart-beta") || starts_with_word("xychart") {
        DiagramKind::XyChart
    } else if first == "sequencediagram" {
        DiagramKind::Sequence
    } else if first == "classdiagram" {
        DiagramKind::Class
    } else if first == "erdiagram" {
        DiagramKind::Er
    } else if starts_with_word("pie") {
        DiagramKind::Pie
    } else {
        DiagramKind::Flowchart
    }
}

/// JavaScript `\w` as used by the header regex `\b` boundary.
const fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Narrowest and widest a front matter title row is wrapped to, in columns.
const TITLE_WIDTH: (usize, usize) = (20, 60);

/// `art` under a first row holding `title`. The title is wrapped to the diagram's width, kept
/// within [`TITLE_WIDTH`], so it does not make a diagram wider than a pane it fits. Empty `art`
/// stays empty: the source is shown instead.
fn titled(title: &str, art: String) -> String {
    if art.trim().is_empty() {
        return art;
    }
    let widest = art
        .lines()
        .map(|line| text::display_width(line.trim_end()))
        .max()
        .unwrap_or(0);
    let width = widest.clamp(TITLE_WIDTH.0, TITLE_WIDTH.1);
    format!("{}\n{art}", text::wrap_label(title, width))
}

/// Render Mermaid source to a multi-line Unicode string, dispatching
/// on the detected diagram type. A front matter `title` is the first row of a diagram that has no
/// title of its own.
///
/// # Errors
/// Flowchart/state sources with an empty body or an unrecognized header.
pub fn render(text: &str, options: &RenderOptions) -> Result<String, ParseError> {
    let (front_matter, body) = split_prelude(text);
    let title = front_matter_title(front_matter);
    let kind = detect_diagram_kind(body);
    let art = match kind {
        DiagramKind::XyChart => xychart::render(body),
        DiagramKind::Sequence => sequence::render(body),
        DiagramKind::Class => class::render(body),
        DiagramKind::Er => er::render(body),
        DiagramKind::Pie => pie::render(body, title.as_deref()),
        DiagramKind::Flowchart => flowchart::render(
            body,
            flowchart::AsciiConfig {
                padding_x: options.padding_x,
                padding_y: options.padding_y,
                box_border_padding: options.box_border_padding,
                direction: flowchart::LayoutDirection::TD,
            },
            options.direction,
            flowchart::Limits {
                max_edges: options.max_edges,
                max_depth: options.max_subgraph_depth,
                max_canvas_cells: options.max_canvas_cells,
            },
        )?,
    };
    // A pie places the title itself, above its column header.
    let title = title.filter(|_| match kind {
        DiagramKind::Pie => false,
        DiagramKind::XyChart => xychart::parser::parse_xy_chart(body).title.is_none(),
        _ => true,
    });
    Ok(match title {
        Some(title) => titled(&title, art),
        None => art,
    })
}


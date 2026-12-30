use crate::mock_design::{Slot, with_docked_theme};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use ratatui::Frame;
use std::borrow::Cow;

/// Ids of the column tabs that read the transcript tree (`usage`, `models`, `proxy`, `irc`).
pub fn column_tree_tab_ids() -> [&'static str; 4] {
    ["usage", "models", "proxy", "irc"]
}
const NUMERALS: [&str; 15] = [
    "¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹", "¹⁰", "¹¹", "¹²", "¹³", "¹⁴", "¹⁵",
];

/// An extension tab's id, title and body, as the chat's panel document carries it.
#[derive(Clone, Debug)]
pub struct ExtensionTab {
    pub id: String,
    pub title: String,
    pub body: String,
}

// Loaded extension tabs for this paint. The chat render path has no Kernel
// argument (see `column::render_live`), so the chat sets them from its panel
// document with `set_extension_tabs` before paint. The column tabs stay first;
// these append after them.
thread_local! {
    static EXTENSION_TABS: std::cell::RefCell<Vec<ExtensionTab>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Replace the extension tabs the strip and body will render.
pub fn set_extension_tabs(tabs: Vec<ExtensionTab>) {
    EXTENSION_TABS.with(|slot| *slot.borrow_mut() = tabs);
}

// The Rules tab's rows, one string per rule, published by the chat before paint. The chat
// builds each string; the docked column paints it as-is.
thread_local! {
    static RULES_ROWS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Replace the rows the docked Rules tab paints, one line each.
pub fn set_rules_rows(rows: Vec<String>) {
    RULES_ROWS.with(|slot| *slot.borrow_mut() = rows);
}

/// Run `f` on the Rules rows last set by `set_rules_rows`, without copying them.
pub(crate) fn with_rules_rows<R>(f: impl FnOnce(&[String]) -> R) -> R {
    RULES_ROWS.with(|slot| f(&slot.borrow()))
}

/// Who draws a column tab's body: the tab's own renderer, or the rows the host hands `draw`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColumnFace {
    Native,
    Rows,
}

/// One built-in column tab: its id (`"agents"` ...), the label the strip and the popup card draw,
/// the short label the strip draws when the full one does not fit, and its face.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnTab {
    pub id: &'static str,
    pub label: Cow<'static, str>,
    pub short: Cow<'static, str>,
    pub face: ColumnFace,
}

/// The built-in tabs this paint shows, in order, the sizes of the strip's groups in that order (empty
/// is one flat strip), and the built-in tabs the strip leaves out, which `add_tab` may pin.
#[derive(Default, PartialEq, Eq)]
struct Catalog {
    shown: Vec<ColumnTab>,
    groups: Vec<usize>,
    absent: Vec<ColumnTab>,
}

thread_local! {
    static CATALOG: std::cell::RefCell<Catalog> = std::cell::RefCell::new(Catalog::default());
    /// Ids `add_tab` appended for tabs the chat's `panel.tabs` leaves out, kept across `set_column_tabs`.
    static PINNED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Replace the tabs the strip, the docked column and the popup draw: `tabs` in draw order, `groups` the group
/// sizes in that order (empty is one flat strip). `absent` are the built-in tabs `tabs` leaves out. A tab
/// `add_tab` pinned stays after `tabs` for the life of the chat: `panel.tabs` is read once at chat start, so a
/// changed list takes effect at the next chat (docs/panel.md).
pub fn set_column_tabs(tabs: Vec<ColumnTab>, groups: &[usize], absent: Vec<ColumnTab>) {
    CATALOG.with(|slot| {
        let mut catalog = slot.borrow_mut();
        if catalog.shown == tabs && catalog.groups == groups && catalog.absent == absent {
            return;
        }
        catalog.shown = tabs;
        catalog.groups = groups.to_vec();
        catalog.absent = absent;
        PINNED.with(|pinned| {
            for id in pinned.borrow().iter() {
                if catalog.shown.iter().any(|tab| tab.id == id.as_str()) {
                    continue;
                }
                if let Some(at) = catalog.absent.iter().position(|tab| tab.id == id.as_str()) {
                    let tab = catalog.absent.remove(at);
                    catalog.shown.push(tab);
                }
            }
        });
    });
}

fn static_count() -> usize {
    CATALOG.with(|slot| slot.borrow().shown.len())
}

/// The built-in id of the tab at strip index `index`, `None` for an extension slot.
pub fn builtin_id_at(index: usize) -> Option<&'static str> {
    CATALOG.with(|slot| slot.borrow().shown.get(index).map(|tab| tab.id))
}

/// The built-in id of the tab at `index` when its own renderer draws the body; `None` for an extension slot
/// and for a tab whose body is the host's rows.
pub fn native_id_at(index: usize) -> Option<&'static str> {
    (face_at(index) == Some(ColumnFace::Native)).then(|| builtin_id_at(index)).flatten()
}

/// The face of the static tab at strip index `index`, `None` for an extension slot.
pub fn face_at(index: usize) -> Option<ColumnFace> {
    CATALOG.with(|slot| slot.borrow().shown.get(index).map(|tab| tab.face))
}

/// The label of the built-in tab at strip index `index`, `None` for an extension slot.
pub fn builtin_label_at(index: usize) -> Option<String> {
    builtin_label(index).map(Cow::into_owned)
}

/// `builtin_label_at` without an owned copy: a published static label is borrowed, not allocated.
fn builtin_label(index: usize) -> Option<Cow<'static, str>> {
    CATALOG.with(|slot| slot.borrow().shown.get(index).map(|tab| tab.label.clone()))
}

/// The strip index of the tab drawn with the label `name`, or of the built-in tab with the id `name`,
/// matched case-insensitively.
pub fn index_of(name: &str) -> Option<usize> {
    (0..tab_count()).find(|index| {
        label_at(*index).eq_ignore_ascii_case(name)
            || builtin_id_at(*index).is_some_and(|id| id.eq_ignore_ascii_case(name))
    })
}

/// Strip index of the tab drawn with the label `name`, built-in or extension, matched case-insensitively.
fn catalog_index_of_label(name: &str) -> Option<usize> {
    (0..tab_count()).find(|index| label_at(*index).eq_ignore_ascii_case(name))
}

/// Strip index of the built-in tab `name`, by id or label. A tab `panel.tabs` leaves out (Hooks, Gates, Providers,
/// Queue) is appended to the strip, so `frank --tab <Name>` opens the column tab its name gives.
pub fn add_tab(name: &str) -> Option<usize> {
    // A built-in id wins over any painted title, an extension's included: `/panel Fleet` names the built-in the
    // design draws, so an extension titled `Fleet` must not take the pin the built-in needs.
    if let Some(index) = (0..tab_count()).find(|index| builtin_id_at(*index).is_some_and(|id| id.eq_ignore_ascii_case(name))) {
        return Some(index);
    }
    if let Some(index) = catalog_index_of_label(name) {
        return Some(index);
    }
    CATALOG.with(|slot| {
        let mut catalog = slot.borrow_mut();
        let at = catalog
            .absent
            .iter()
            .position(|tab| tab.id.eq_ignore_ascii_case(name))
            .or_else(|| catalog.absent.iter().position(|tab| tab.label.eq_ignore_ascii_case(name)))?;
        let tab = catalog.absent.remove(at);
        PINNED.with(|pinned| pinned.borrow_mut().push(tab.id.to_owned()));
        catalog.shown.push(tab);
        Some(catalog.shown.len() - 1)
    })
}

fn tab_count() -> usize {
    static_count() + EXTENSION_TABS.with(|slot| slot.borrow().len())
}

fn tab_title(index: usize) -> Cow<'static, str> {
    if let Some(label) = builtin_label(index) {
        label
    } else {
        EXTENSION_TABS.with(|slot| {
            slot.borrow()
                .get(index - static_count())
                .map(|tab| Cow::Owned(tab.title.clone()))
                .unwrap_or(Cow::Borrowed(""))
        })
    }
}

/// The short label of the tab at strip index `index`: a built-in's `short`, or the title of an
/// extension tab, which has no short label.
fn tab_short(index: usize) -> Cow<'static, str> {
    CATALOG
        .with(|slot| slot.borrow().shown.get(index).map(|tab| tab.short.clone()))
        .unwrap_or_else(|| tab_title(index))
}

/// Whether the shown column tabs are the redesign's: its tabs carry a short label distinct from
/// the full one (classic sets the two equal), and Home heads it.
pub(crate) fn is_redesign() -> bool {
    CATALOG.with(|slot| {
        slot.borrow()
            .shown
            .iter()
            .any(|tab| tab.short != tab.label || tab.id == "home")
    })
}

/// The label of the tab at strip index `active`, builtin or extension, without an owned copy: a published
/// built-in label is borrowed. Out of range is the last tab.
pub fn label_cow_at(active: usize) -> Cow<'static, str> {
    let n = tab_count();
    if n == 0 {
        return Cow::Borrowed("");
    }
    tab_title(active.min(n - 1))
}

/// The display label of the tab at strip index `active`, builtin or extension. Out of range is the last tab.
pub fn label_at(active: usize) -> String {
    label_cow_at(active).into_owned()
}

/// Runs `f` on the display label of the tab at strip index `active` (the last tab when out of range) without
/// copying it: `label_at` for a caller that only reads the label.
pub fn with_label_at<R>(active: usize, f: impl FnOnce(&str) -> R) -> R {
    let n = tab_count();
    if n == 0 {
        return f("");
    }
    let index = active.min(n - 1);
    let label = label_cow_at(index);
    f(&label)
}

/// Body of the extension tab at strip index `active`.
///
/// Static tabs occupy the strip's first slots and never have an extension body. Extension
/// tabs follow, in the order `set_extension_tabs` was given. The body is the tab whose
/// `id` is at that slot, not the tab whose title equals the label, so two
/// extensions that share a title keep their own bodies.
///
/// `active` is clamped the same way `label_at` clamps it, so a stale index left
/// behind by a shrinking strip names the last tab instead of nothing. A slot
/// whose `id` is repeated across extensions, or an index past the end, paints an
/// empty body: the strip order and the tab registry can disagree, and paint must
/// not abort over it.
pub fn extension_body(active: usize) -> String {
    let index = active.min(tab_count().saturating_sub(1));
    if index < static_count() {
        return String::new();
    }
    let slot = index - static_count();
    EXTENSION_TABS.with(|tabs| {
        let tabs = tabs.borrow();
        let Some(tab) = tabs.get(slot) else {
            return String::new();
        };
        // Identity is ExtensionTab.id from registerTab, not the title. A repeated
        // id is not a stable identity, so that slot has no body.
        if tabs
            .iter()
            .filter(|candidate| candidate.id == tab.id)
            .count()
            != 1
        {
            return String::new();
        }
        tab.body.clone()
    })
}

fn numeral(index: usize) -> Cow<'static, str> {
    if index < NUMERALS.len() {
        Cow::Borrowed(NUMERALS[index])
    } else {
        Cow::Owned(superscript(index + 1))
    }
}

/// A place number in superscript digits, for a tab past the built-in numerals.
fn superscript(place: usize) -> String {
    const DIGITS: [char; 10] = ['⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹'];
    place
        .to_string()
        .chars()
        .filter_map(|digit| digit.to_digit(10))
        .map(|digit| DIGITS[digit as usize])
        .collect()
}

/// How much of a tab's name the strip draws for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Name {
    Full,
    Short,
    /// The first three characters of the short name, for a tab the short row cannot hold.
    Abbrev,
    Digit,
}

/// The text of the tab at strip index `index`: its place numeral, its label in `name`'s form,
/// and for Inbox the open-item count when there is one (not when only the numeral is drawn).
/// Drawing and hit testing both read this.
fn item(index: usize, name: Name) -> String {
    let mark = numeral(index);
    let title = match name {
        Name::Full => tab_title(index),
        Name::Short => tab_short(index),
        Name::Abbrev => Cow::Owned(tab_short(index).chars().take(3).collect::<String>()),
        Name::Digit => Cow::Borrowed(""),
    };
    let mut item = String::with_capacity(mark.len() + title.len());
    item.push_str(&mark);
    item.push_str(&title);
    if name != Name::Digit && builtin_id_at(index) == Some("inbox") {
        let open = crate::ui::tabs::inbox::count();
        if open > 0 {
            item.push_str(&format!(" {open}"));
        }
    }
    item
}

/// How many tabs the strip and panel navigation share, static plus loaded extensions.
pub fn len() -> usize {
    tab_count()
}

const SEPARATOR: &str = " │ ";

/// The width from which the grouped strip draws whole. The default of `panel.dockCols` (60): a docked column reaches
/// it at 104 terminal cells (the chat's 40, the gap, divider and two blank cells).
const GROUPED_MIN_COLS: usize = 60;
/// The flat window's width below `GROUPED_MIN_COLS`. The default of `panel.minCols` (30), the narrowest docked column.
const FLAT_COLS: usize = 30;

/// One drawn piece of the strip. The strip is a list of these; `window`, `tab_at` and `render`
/// all read the same list, so a click and a paint cannot disagree about where a tab is.
#[derive(Clone, PartialEq)]
enum Segment {
    /// A tab's numeral and label (or its numeral alone), by strip index.
    Tab(usize, Name),
    /// The gap between two tabs of one group.
    Space,
    /// The `│` between two groups, or between two tabs of the flat strip.
    Separator,
    /// The collapsed More group. `hit` is the tab a click selects: the selected tab when it is
    /// in the group (`open`), otherwise the group's first tab.
    More { hit: usize, open: bool },
    /// The `‹N` and `+N more` markers of the flat window.
    Marker(String),
}

fn segment_text(segment: &Segment) -> String {
    match segment {
        Segment::Tab(index, name) => item(*index, *name),
        Segment::Space => " ".to_owned(),
        Segment::Separator => SEPARATOR.to_owned(),
        Segment::More { hit, open: true } => format!("⋯{}", tab_title(*hit)),
        Segment::More { open: false, .. } => "⋯More".to_owned(),
        Segment::Marker(text) => text.clone(),
    }
}

fn segments_text(segments: &[Segment]) -> String {
    segments.iter().map(segment_text).collect()
}

/// Whether the strip is grouped. Empty group sizes mean one flat strip.
fn grouped() -> bool {
    CATALOG.with(|slot| !slot.borrow().groups.is_empty())
}

/// The strip's static tabs as strip-index ranges, one per configured group. Sizes that run out
/// before the last tab leave the rest in the last group; sizes past the last tab are dropped.
fn group_ranges() -> Vec<std::ops::Range<usize>> {
    let n = static_count();
    CATALOG.with(|slot| {
        let mut start = 0;
        let mut ranges = Vec::new();
        for size in slot.borrow().groups.iter() {
            let end = (start + size).min(n);
            if end > start {
                ranges.push(start..end);
            }
            start = end;
        }
        if start < n
            && let Some(last) = ranges.last_mut() {
                last.end = n;
            }
        ranges
    })
}

/// The grouped strip: each group's tabs joined by a space, groups joined by `│`. With two or
/// more configured groups the last one collapses to a More slot. Extension tabs follow as one
/// group of their own, drawn in full.
fn grouped_segments(active: usize) -> Vec<Segment> {
    let active = active.min(tab_count().saturating_sub(1));
    let mut ranges = group_ranges();
    let collapsed = (ranges.len() >= 2).then(|| ranges.len() - 1);
    let extensions = static_count()..tab_count();
    if !extensions.is_empty() {
        ranges.push(extensions);
    }
    let mut segments = Vec::new();
    for (group, range) in ranges.into_iter().enumerate() {
        if group > 0 {
            segments.push(Segment::Separator);
        }
        if Some(group) == collapsed {
            let open = range.contains(&active);
            let hit = if open { active } else { range.start };
            segments.push(Segment::More { hit, open });
            continue;
        }
        for index in range.clone() {
            if index > range.start {
                segments.push(Segment::Space);
            }
            segments.push(Segment::Tab(index, Name::Full));
        }
    }
    segments
}

/// The flat window showing tabs `lo..hi`, with `‹lo` before and `+N more` after when cut.
fn flat_segments(lo: usize, hi: usize) -> Vec<Segment> {
    let mut segments = Vec::new();
    if lo > 0 {
        segments.push(Segment::Marker(format!("‹{lo} ")));
    }
    for index in lo..hi {
        if index > lo {
            segments.push(Segment::Separator);
        }
        segments.push(Segment::Tab(index, Name::Full));
    }
    if hi < tab_count() {
        if hi > lo {
            segments.push(Segment::Separator);
        }
        segments.push(Segment::Marker(format!("+{} more", tab_count() - hi)));
    }
    segments
}

/// The redesign strip: every tab on one row, in order, with no More slot. Full names when they all
/// fit. Otherwise the active tab keeps its short name, and the other tabs, nearest the active one
/// first, each take the three-character form while the row fits; then, in the same order, each of
/// those takes its short name while the row still fits. A tab whose three-character form does not
/// fit draws only its numeral.
fn redesign_segments(active: usize, width: usize) -> Vec<Segment> {
    let n = tab_count();
    if n == 0 {
        return Vec::new();
    }
    let active = active.min(n - 1);
    let static_n = static_count();
    let row = |names: &[Name]| -> Vec<Segment> {
        let mut segments = Vec::with_capacity(n);
        for (index, name) in names.iter().enumerate() {
            if index > 0 {
                if index == static_n {
                    segments.push(Segment::Separator);
                } else {
                    segments.push(Segment::Space);
                }
            }
            segments.push(Segment::Tab(index, *name));
        }
        segments
    };
    let full = row(&vec![Name::Full; n]);
    if display_width(&segments_text(&full)) <= width {
        return full;
    }
    let mut names = vec![Name::Digit; n];
    names[active] = Name::Short;
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|index| index.abs_diff(active));
    for &index in &order {
        if index == active {
            continue;
        }
        names[index] = Name::Abbrev;
        if display_width(&segments_text(&row(&names))) > width {
            names[index] = Name::Digit;
        }
    }
    // The cells the three-character forms leave over go to the short names, in the same order; a tab
    // whose short name does not fit keeps its three-character form.
    for &index in &order {
        if names[index] != Name::Abbrev {
            continue;
        }
        names[index] = Name::Short;
        if display_width(&segments_text(&row(&names))) > width {
            names[index] = Name::Abbrev;
        }
    }
    row(&names)
}

/// The strip's segments for this paint. A grouped strip shows every group while it fits `width`. When it
/// does not fit, and for a flat strip, it shows the widest window of whole tabs that holds the active tab
/// within `width`, with `‹N` and `+N more` for the tabs cut off, as the mockup's narrow strip does.
fn strip_segments(active: usize, width: usize) -> Vec<Segment> {
    if is_redesign() {
        return redesign_segments(active, width);
    }
    if grouped() && width >= GROUPED_MIN_COLS {
        let segments = grouped_segments(active);
        if display_width(&segments_text(&segments)) <= width {
            return segments;
        }
    }
    // Below the grouped width the window is one fixed size, so a narrow column draws the same strip at
    // every width under it and the strip changes shape only where the grouped strip starts to fit.
    let width = if width >= GROUPED_MIN_COLS { width } else { width.min(FLAT_COLS) };
    let n = tab_count();
    if n == 0 || width == 0 {
        return Vec::new();
    }
    let active = active.min(n - 1);
    let mut lo = 0;
    loop {
        for hi in (lo + 1..=n).rev() {
            if lo <= active && active < hi {
                let candidate = flat_segments(lo, hi);
                if display_width(&segments_text(&candidate)) <= width {
                    return candidate;
                }
            }
        }
        lo += 1;
        if lo > active {
            return vec![Segment::Tab(active, Name::Full)];
        }
    }
}

fn display_width(text: &str) -> usize {
    // Every symbol used by the strip (ASCII, superscript numerals, ‹, │ and ⋯) is one cell.
    text.chars().count()
}

/// Return the tab index under the zero-based strip cell `x`. A click on the More slot selects
/// the selected tab inside More, or the More group's first tab when none is selected.
/// Separators, spaces and the flat window's markers are not tabs.
pub fn tab_at(active: usize, width: usize, x: usize) -> Option<usize> {
    let mut offset = 0;
    for segment in strip_segments(active, width) {
        let end = offset + segment_text(&segment).chars().count();
        if x >= offset && x < end {
            return match segment {
                Segment::Tab(index, _) | Segment::More { hit: index, .. } => Some(index),
                Segment::Space | Segment::Separator | Segment::Marker(_) => None,
            };
        }
        offset = end;
    }
    None
}

/// Render the numbered tabs into one row, styling each segment by its kind.
pub fn render(frame: &mut Frame<'_>, area: Rect, active: usize) {
    let active = active.min(tab_count().saturating_sub(1));
    let (selected, idle) = with_docked_theme(|th| {
        (th.bold(Slot::TabActive).patch(th.bg(Slot::TabActiveBg)), th.fg(Slot::TabIdle))
    });
    let spans: Vec<Span<'static>> = strip_segments(active, area.width as usize)
        .iter()
        .map(|segment| {
            let style = match segment {
                Segment::Tab(index, _) if *index == active => selected,
                Segment::More { open: true, .. } => selected,
                Segment::Tab(..) => idle,
                Segment::More { open: false, .. } | Segment::Marker(_) => {
                    Style::default().fg(Color::Indexed(245))
                }
                Segment::Separator => Style::default().fg(Color::Indexed(240)),
                Segment::Space => Style::default(),
            };
            Span::styled(segment_text(segment), style)
        })
        .collect();
    Line::from(spans).render(area, frame.buffer_mut());
}


//! The redesign's session column: the column right of the transcript that `chat.design = redesign`
//! draws at wide widths (`chat.sidebarMinCols`, `chat.sidebarCols`). It is NOT the side panel
//! (`frank-sidebar`, whose layout is `panel` and whose feed is `sidebar_feed`): the side panel docks
//! or pops up under either design, and the session column only draws while no side panel is docked.

use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use super::look::Look;
use super::model::JumpRow;
use super::panel::{PanelMode, PanelView, body};
use super::select_list::cut;

/// The redesign's session column, at the right of the body: `sidebarCols` wide, divider included.
/// `None` when the design is classic, the screen is narrower than `sidebarMinCols`, the panel is
/// docked (the docked panel owns the right edge), or the column would leave the chat narrower than
/// its docked minimum (`panel.chatMinCols`) or no columns at all.
pub fn sidebar_area(area: Rect, view: Option<&PanelView>, footer: bool, look: &Look) -> Option<Rect> {
    if !look.redesign
        || area.width < look.sidebar_min_cols
        || view.is_some_and(|view| view.mode == PanelMode::Docked)
    {
        return None;
    }
    let body = body(area, footer);
    let cols = look.sidebar_cols.min(body.width);
    let chat_cols = body.width.saturating_sub(cols).saturating_sub(1);
    let min_chat_cols = view.map_or(1, |view| view.chat_min_cols.max(1));
    if chat_cols < min_chat_cols {
        return None;
    }
    Some(Rect::new(body.right() - cols, body.y, cols, body.height))
}

/// Paints the session column on `frame` when `sidebar_area` gives it one, drawing `sections`.
/// `in_view` is the transcript entry whose rows are in view, drawn with the Jump section's `›`
/// marker; `None` draws no marker.
pub fn paint(
    frame: &mut Frame<'_>,
    view: Option<&PanelView>,
    footer: bool,
    look: &Look,
    sections: &[SidebarSection<'_>],
    in_view: Option<usize>,
) {
    if let Some(area) = sidebar_area(frame.area(), view, footer, look) {
        draw(frame, area, sections, look, in_view);
    }
}

/// One section of the session column.
#[derive(Debug, Clone, PartialEq)]
pub enum SidebarSection<'a> {
    /// The session's title, the column's first row, with no heading above it.
    Title(&'a str),
    /// A headed section: the heading row, then one row per `(title, age, is_current)` triple; the
    /// current session's row is drawn with a `●` marker, the others with a `○`.
    Sessions {
        heading: &'a str,
        rows: Vec<(&'a str, &'a str, bool)>,
    },
    /// The workspace the chat runs in: the heading row above the workspace rows, then its working
    /// directory, then a `⎇ <branch> · <n> changed` row.
    Workspace {
        /// The heading row above the workspace rows.
        heading: &'a str,
        cwd: &'a str,
        branch: &'a str,
        changed: usize,
    },
    /// The session's token usage: input and output token totals and the cache hit percent, `None`
    /// when no prompt token is recorded.
    Usage {
        input: u64,
        output: u64,
        cache_hit_pct: Option<f64>,
    },
    /// The context window meter: a `Context` heading, a meter across the section width filled in
    /// proportion to `used`/`limit`, then the used and limit token counts with the percentage.
    Context { used: u64, limit: u64, percent: f64 },
    /// The Jump section: one row per user message, most recent first, the entry last picked there,
    /// which is drawn in the focus accent, and the entry in view, which is drawn with a `›` marker.
    Jump {
        rows: Vec<JumpRow>,
        selected: Option<usize>,
    },
}

/// One Jump row's place on screen: the entry it jumps to and the rect its text covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JumpRowLayout {
    pub entry: usize,
    pub rect: Rect,
}

/// What one painted row of the session column shows.
enum ColumnRow<'s, 'a> {
    /// The empty row between two sections.
    Blank,
    Title(&'a str),
    SectionHeading(&'a str),
    RecentRow {
        title: &'a str,
        age: &'a str,
        is_current: bool,
    },
    /// The Workspace section's second row: the working directory.
    WorkspaceCwd(&'a str),
    /// The Workspace section's third row: the branch and changed-file count.
    WorkspaceGit { branch: &'a str, changed: usize },
    UsageHeading,
    UsageTokens { total: u64 },
    UsageInOut { input: u64, output: u64 },
    UsageCache { cache_hit_pct: Option<f64> },
    ContextHeading,
    ContextBar { used: u64, limit: u64 },
    ContextCounts { used: u64, limit: u64, percent: f64 },
    Jump { row: &'s JumpRow, selected: bool },
}

/// The session column's rows on `area` for `sections`, top to bottom: each row's text rect and
/// what it shows. A title takes one row, the workspace a heading row, then its cwd row, then a
/// `⎇ <branch> · <n> changed` row, the Context section a heading row and two rows, the Usage section
/// a heading row and three rows, the Jump section a heading row then one row per jump row, from the
/// column's third column to its right edge, and the Recent section a heading row then one row per
/// recent row. One blank row sits between each section and the one above it (the titles run
/// together). Rows past the bottom of `area` are dropped.
fn column_layout<'s, 'a>(
    area: Rect,
    sections: &'s [SidebarSection<'a>],
) -> Vec<(Rect, ColumnRow<'s, 'a>)> {
    let room = area.width.saturating_sub(2);
    if room == 0 {
        return Vec::new();
    }
    let mut rows = Vec::new();
    for section in sections {
        if !rows.is_empty() && !matches!(section, SidebarSection::Title(_)) {
            rows.push(ColumnRow::Blank);
        }
        match section {
            SidebarSection::Title(title) => rows.push(ColumnRow::Title(*title)),
            SidebarSection::Sessions { heading, rows: recent } => {
                rows.push(ColumnRow::SectionHeading(*heading));
                rows.extend(recent.iter().map(|&(title, age, is_current)| {
                    ColumnRow::RecentRow {
                        title,
                        age,
                        is_current,
                    }
                }));
            }
            SidebarSection::Workspace {
                heading,
                cwd,
                branch,
                changed,
            } => {
                rows.push(ColumnRow::SectionHeading(*heading));
                rows.push(ColumnRow::WorkspaceCwd(*cwd));
                if !branch.is_empty() || *changed > 0 {
                    rows.push(ColumnRow::WorkspaceGit {
                        branch: *branch,
                        changed: *changed,
                    });
                }
            }
            SidebarSection::Usage {
                input,
                output,
                cache_hit_pct,
            } => {
                rows.push(ColumnRow::UsageHeading);
                rows.push(ColumnRow::UsageTokens {
                    total: input.saturating_add(*output),
                });
                rows.push(ColumnRow::UsageInOut {
                    input: *input,
                    output: *output,
                });
                rows.push(ColumnRow::UsageCache {
                    cache_hit_pct: *cache_hit_pct,
                });
            }
            SidebarSection::Context {
                used,
                limit,
                percent,
            } => {
                rows.push(ColumnRow::ContextHeading);
                rows.push(ColumnRow::ContextBar {
                    used: *used,
                    limit: *limit,
                });
                rows.push(ColumnRow::ContextCounts {
                    used: *used,
                    limit: *limit,
                    percent: *percent,
                });
            }
            SidebarSection::Jump { rows: jump, selected } => {
                rows.push(ColumnRow::SectionHeading("JUMP TO  alt+↑↓"));
                rows.extend(jump.iter().map(|row| ColumnRow::Jump {
                    row,
                    selected: *selected == Some(row.entry),
                }));
            }
        }
    }
    rows.into_iter()
        .zip(area.y..area.bottom())
        .map(|(row, y)| (Rect::new(area.x.saturating_add(2), y, room, 1), row))
        .collect()
}

/// Where each Jump row sits in the session column painted over `area` with `sections`, in the
/// order [`draw`] paints them. Empty when the column has no room beside its divider.
pub fn jump_layout(area: Rect, sections: &[SidebarSection<'_>]) -> Vec<JumpRowLayout> {
    column_layout(area, sections)
        .into_iter()
        .filter_map(|(rect, row)| match row {
            ColumnRow::Jump { row, .. } => Some(JumpRowLayout {
                entry: row.entry,
                rect,
            }),
            ColumnRow::Blank
            | ColumnRow::Title(_)
            | ColumnRow::SectionHeading(_)
            | ColumnRow::RecentRow { .. }
            | ColumnRow::WorkspaceCwd(_)
            | ColumnRow::WorkspaceGit { .. }
            | ColumnRow::UsageHeading
            | ColumnRow::UsageTokens { .. }
            | ColumnRow::UsageInOut { .. }
            | ColumnRow::UsageCache { .. }
            | ColumnRow::ContextHeading
            | ColumnRow::ContextBar { .. }
            | ColumnRow::ContextCounts { .. } => None,
        })
        .collect()
}

/// The entry index of the Jump row under `(x, y)` in the session column painted over `area` with
/// rows from [`jump_layout`], or `None` when the point is outside the column or on a row that is
/// not a Jump row.
pub fn jump_hit(area: Rect, rows_layout: &[JumpRowLayout], x: u16, y: u16) -> Option<usize> {
    if !area.contains(Position::new(x, y)) {
        return None;
    }
    rows_layout
        .iter()
        .find(|row| row.rect.contains(Position::new(x, y)))
        .map(|row| row.entry)
}

/// Draws the session column on `area`: a vertical divider glyph in the first column, then each
/// section on its own rows from the third column, clipped to `area`. `in_view` is the transcript
/// entry whose rows are in view, drawn with the Jump section's `›` marker; `None` draws no marker.
/// An empty area draws nothing.
pub fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    sections: &[SidebarSection<'_>],
    look: &Look,
    in_view: Option<usize>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let divider = Line::from(Span::styled(
        look.theme.frame_vertical.clone(),
        Style::default().fg(Color::Indexed(look.theme.rule_colour)),
    ));
    let rows = vec![divider; usize::from(area.height)];
    frame.render_widget(
        Paragraph::new(rows),
        Rect::new(area.x, area.y, 1, area.height),
    );
    let body = Style::default().fg(Color::Indexed(look.theme.body));
    let heading_style = Style::default().fg(Color::Indexed(look.theme.heading_colour));
    let age_style = Style::default().fg(Color::Indexed(look.theme.timestamp));
    for (rect, row) in column_layout(area, sections) {
        let line = match row {
            ColumnRow::Blank => Line::raw(""),
            ColumnRow::Title(title) => Line::styled(title, body),
            ColumnRow::SectionHeading(heading) => Line::styled(heading, heading_style),
            ColumnRow::RecentRow {
                title,
                age,
                is_current,
            } => {
                let marker = if is_current { "● " } else { "○ " };
                let label = format!("{marker}{title}");
                let gap = usize::from(rect.width.saturating_sub(2))
                    .saturating_sub(label.chars().count() + age.chars().count() + 1);
                Line::from(vec![
                    Span::styled(format!("{label}{:gap$} ", "", gap = gap), body),
                    Span::styled(age, age_style),
                ])
            }
            ColumnRow::WorkspaceCwd(cwd) => Line::styled(cwd, body),
            ColumnRow::WorkspaceGit { branch, changed } => {
                Line::styled(format!("⎇ {branch} · {changed} changed"), body)
            }
            ColumnRow::UsageHeading => Line::styled("USAGE", heading_style),
            ColumnRow::UsageTokens { total } => Line::styled(format!("tokens   {total}"), body),
            ColumnRow::UsageInOut { input, output } => {
                Line::styled(format!("in / out {input} / {output}"), body)
            }
            ColumnRow::UsageCache { cache_hit_pct } => {
                let cache = match cache_hit_pct {
                    Some(pct) => format!("{pct:.0}% hit"),
                    None => "-".to_owned(),
                };
                Line::styled(format!("cache    {cache}"), body)
            }
            ColumnRow::ContextHeading => Line::styled("CONTEXT", body),
            ColumnRow::ContextBar { used, limit } => {
                let width = usize::from(rect.width);
                let ratio = if limit == 0 {
                    0.0
                } else {
                    used as f64 / limit as f64
                };
                let filled = ((ratio * width as f64).round() as usize).min(width);
                let bar = format!(
                    "{}{}",
                    look.theme.footer.bar_filled.repeat(filled),
                    look.theme.footer.bar_empty.repeat(width - filled)
                );
                Line::styled(bar, body)
            }
            ColumnRow::ContextCounts {
                used,
                limit,
                percent,
            } => Line::styled(format!("{used} / {limit} tokens ({percent:.1}%)"), body),
            ColumnRow::Jump { row, selected } => {
                let marker = if in_view == Some(row.entry) {
                    Span::styled(
                        "› ",
                        Style::default().fg(Color::Indexed(look.theme.focus_accent)),
                    )
                } else {
                    Span::styled("  ", body)
                };
                let width = usize::from(rect.width.saturating_sub(2));
                let text = cut(&row.preview, width, &look.theme.ellipsis);
                let text_style = if selected {
                    Style::default().fg(Color::Indexed(look.theme.focus_accent))
                } else {
                    body
                };
                Line::from(vec![marker, Span::styled(text, text_style)])
            }
        };
        frame.render_widget(Paragraph::new(line), rect);
    }
}

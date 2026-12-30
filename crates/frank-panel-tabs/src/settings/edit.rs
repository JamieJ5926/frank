//! The inline edit an Enter opened on a Settings key: typed text, or a list of the values a key with
//! fixed members takes. The edit stays open until its value is written or it is dropped, so a
//! refused value keeps its text and shows why under the key's row.

use frank_tui::utils::{visible_width, wrap_text_with_ansi};
use frank_tui_chat::chat::PanelLook;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::printable;
use crate::{Tone, tone_colour};

/// Cells the block's text sits right of the key's id.
const INDENT: &str = "  ";

#[derive(Debug, Clone)]
pub(super) struct Editing {
    pub(super) id: String,
    draft: Draft,
    /// Why the last Enter was refused.
    error: Option<String>,
}

#[derive(Debug, Clone)]
enum Draft {
    Text(String),
    /// `at` marks a member; `None` when the value is none of them and the mark has not moved.
    Choice {
        members: &'static [&'static str],
        at: Option<usize>,
    },
}

impl Editing {
    /// An edit of key `id`, now `value`: a list marking `value` when the key has `members`, with
    /// nothing marked when `value` is none of them, else the value as text, empty when it is `unset`.
    pub(super) fn new(id: &str, value: &str, members: Option<&'static [&'static str]>) -> Self {
        let draft = match members {
            Some(members) => Draft::Choice {
                members,
                at: members.iter().position(|member| *member == value),
            },
            None if value == "unset" => Draft::Text(String::new()),
            None => Draft::Text(value.to_owned()),
        };
        Self {
            id: id.to_owned(),
            draft,
            error: None,
        }
    }

    /// The value Enter writes; none while a list marks nothing.
    pub(super) fn value(&self) -> Option<&str> {
        match &self.draft {
            Draft::Text(text) => Some(text),
            Draft::Choice { members, at } => at.and_then(|at| members.get(at).copied()),
        }
    }

    pub(super) fn choosing(&self) -> bool {
        matches!(self.draft, Draft::Choice { .. })
    }

    pub(super) fn refuse(&mut self, error: String) {
        self.error = Some(error);
    }

    /// A key other than Enter and Escape. Text takes printable characters and backspace, and a shown
    /// error follows the text, so it goes once the text parses. A list takes up, down, `k` and `j`,
    /// and swallows the other typed characters so none lands in the chat's input.
    pub(super) fn key(&mut self, name: &str) -> bool {
        match &mut self.draft {
            Draft::Text(text) => {
                match name {
                    "backspace" => {
                        text.pop();
                    }
                    character if printable(character) => text.push_str(character),
                    _ => return false,
                }
                if self.error.is_some() {
                    self.error = frank_settings::value_edit(&self.id, text)
                        .err()
                        .map(|error| format!("{error:#}"));
                }
            }
            Draft::Choice { members, at } => {
                match name {
                    "down" | "j" => {
                        let last = members.len().saturating_sub(1);
                        *at = Some(at.map_or(0, |at| (at + 1).min(last)));
                    }
                    "up" | "k" => *at = Some(at.map_or(0, |at| at.saturating_sub(1))),
                    "backspace" => return true,
                    character => return printable(character),
                }
                self.error = None;
            }
        }
        true
    }

    /// The value as the detail block prints it: typed text ends in the caret. None while a list
    /// marks nothing, so the block keeps the saved value.
    pub(super) fn shown(&self, look: &PanelLook) -> Option<String> {
        match &self.draft {
            Draft::Text(text) => Some(format!("{text}{}", look.theme.panel_settings_filter_caret)),
            Draft::Choice { .. } => self.value().map(str::to_owned),
        }
    }

    /// The rows under the key's row: the typed text or the members, then the error, all wrapped to
    /// `width`. The cursor glyph starts the row the column must keep on screen, which it finds by
    /// that glyph: the error's last row, else the marked member or the end of the text. A list that
    /// marks nothing draws no glyph.
    pub(super) fn lines(&self, look: &PanelLook, width: usize) -> Vec<Line<'static>> {
        let glyph = &look.theme.panel_hooks_cursor;
        let glyph_cells = visible_width(glyph);
        let room = width
            .saturating_sub(glyph_cells + visible_width(INDENT))
            .max(1);
        let colour = |index| Style::default().fg(Color::Indexed(index));
        let selected = colour(look.theme.panel_tab_selected);
        let mut rows: Vec<(String, Style)> = match &self.draft {
            Draft::Text(_) => wrap_text_with_ansi(&self.shown(look).unwrap_or_default(), room)
                .into_iter()
                .map(|row| (row, selected))
                .collect(),
            Draft::Choice { members, at } => members
                .iter()
                .enumerate()
                .map(|(index, member)| {
                    let style = if Some(index) == *at {
                        selected
                    } else {
                        colour(look.theme.panel_value)
                    };
                    ((*member).to_owned(), style)
                })
                .collect(),
        };
        let mut mark = match &self.draft {
            Draft::Text(_) => Some(rows.len().saturating_sub(1)),
            Draft::Choice { at, .. } => *at,
        };
        if let Some(error) = &self.error {
            let style = colour(tone_colour(look, Tone::Fail));
            rows.extend(
                wrap_text_with_ansi(error, room)
                    .into_iter()
                    .map(|row| (row, style)),
            );
            mark = Some(rows.len().saturating_sub(1));
        }
        rows.into_iter()
            .enumerate()
            .map(|(index, (text, style))| {
                let lead = if Some(index) == mark {
                    glyph.clone()
                } else {
                    " ".repeat(glyph_cells)
                };
                Line::from(vec![
                    Span::raw(lead),
                    Span::raw(INDENT),
                    Span::styled(text, style),
                ])
            })
            .collect()
    }
}

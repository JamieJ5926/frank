//! Reads a piece's main file: its title, answer, date and front matter, from the first 24 KB of it.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};

use super::text::{
    answer_of_plain, answer_text, date_in, generic, mostly_noise, norm, plain, readable_name, title_text,
};

/// How much of a main file is read: its front matter and its first paragraphs.
const HEAD_BYTES: u64 = 24 * 1024;

/// The words after the sections a piece's answer is taken from: an `Answer` heading, a paragraph in it.
const ANSWER_HEADINGS: [&str; 8] = [
    "answer",
    "summary",
    "verdict",
    "conclusion",
    "result",
    "bottom line",
    "tl;dr",
    "overview",
];

/// A paragraph that opens with one of these labels is the answer.
const ANSWER_LABELS: [&str; 7] = [
    "answer:",
    "summary:",
    "verdict:",
    "conclusion:",
    "result:",
    "bottom line:",
    "tl;dr:",
];

/// What a piece's main file says about itself.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Read {
    pub title: String,
    /// The readable folder or file name title, used as the fallback for a generic title.
    pub name_title: String,
    pub answer: String,
    /// `YYYY-MM-DD`.
    pub date: String,
    /// The day's time in epoch milliseconds: the file's modified time when it is on that day, else noon that day.
    pub at: u64,
    pub front_topic: Option<String>,
    pub front_project: Option<String>,
    pub front_lane: Option<String>,
}

/// One part of a main file's body: a heading as written, or a paragraph with its lines joined by spaces.
pub enum Block {
    Heading(String),
    Para(String),
}

/// What the main file at `main` says, `name` being its folder or file name, `html` whether it is an HTML page and
/// `modified` its modified time in epoch milliseconds.
pub fn read(main: &Path, name: &str, html: bool, modified: u64) -> io::Result<Read> {
    let mut bytes = Vec::new();
    File::open(main)?.take(HEAD_BYTES).read_to_end(&mut bytes)?;
    let head = String::from_utf8_lossy(&bytes);
    let (front, body) = split_front(&head);
    let front_value = |key: &str| {
        front
            .iter()
            .find(|pair| pair.0 == key && !pair.1.is_empty())
            .map(|pair| pair.1.as_str())
    };
    let front_lane = front_value("lane")
        .map(str::trim)
        .filter(|lane| !lane.is_empty())
        .map(str::to_owned);
    let name_title = if html {
        name_title(name)
    } else {
        title_text(&readable_name(name))
    };
    let title = match front_value("title") {
        Some(title) => title_text(title),
        None if html => html_piece_title(&head, name),
        None => heading_title(body)
            .or_else(|| {
                if front_lane.is_some() {
                    generic_heading_title(body)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| title_text(&readable_name(name))),
    };
    let answer = match front_value("answer") {
        Some(answer) => answer_text(answer),
        None if html => String::new(),
        None => body_answer(body),
    };
    let date = date_in(name)
        .or_else(|| front_value("date").and_then(date_in))
        .unwrap_or_else(|| date_of_ms(modified));
    let at = at_of(&date, modified);
    Ok(Read {
        title,
        name_title,
        answer,
        date,
        at,
        front_topic: front_value("topic").map(str::to_owned),
        front_project: front_value("project").map(str::to_owned),
        front_lane,
    })
}

/// The body of a file's text: what follows its front matter.
pub fn body(text: &str) -> &str {
    split_front(text).1
}

/// The front matter's `key: value` pairs, keys in lower case, and the text after it. A file with no front matter is
/// all body.
fn split_front(text: &str) -> (Vec<(String, String)>, &str) {
    let Some(first) = text.split_inclusive('\n').next() else {
        return (Vec::new(), text);
    };
    if first.trim_end() != "---" {
        return (Vec::new(), text);
    }
    let mut pairs = Vec::new();
    let mut offset = first.len();
    for line in text[offset..].split_inclusive('\n') {
        offset += line.len();
        let trimmed = line.trim();
        if trimmed == "---" {
            return (pairs, &text[offset..]);
        }
        if let Some((key, value)) = trimmed.split_once(':') {
            pairs.push((
                key.trim().to_ascii_lowercase(),
                value.trim().trim_matches(['"', '\'']).to_owned(),
            ));
        }
    }
    (Vec::new(), text)
}

/// The first heading of the body as a title, when it says something: not generic, 12 characters or more, and not
/// mostly paths or code.
fn heading_title(body: &str) -> Option<String> {
    let title = first_heading(body)?;
    (title.chars().count() >= 12 && !generic(&title) && !mostly_noise(&title)).then_some(title)
}

/// A generic first heading (`Question and answer`) of a piece with a front-matter lane, so the panel can still
/// recognise the title as generic and substitute the linked job's goal.
fn generic_heading_title(body: &str) -> Option<String> {
    let title = first_heading(body)?;
    (generic(&title) && !mostly_noise(&title)).then_some(title)
}

fn first_heading(body: &str) -> Option<String> {
    let heading = body
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with('#'))?;
    Some(title_text(heading.trim_start_matches('#')))
}

/// An HTML page's title: a mock-up folder (named with the word `mock`) uses its readable folder name so the user sees
/// what the mock-up is ("Frank portal mock-up"); any other HTML page keeps a descriptive `<title>`.
fn html_piece_title(head: &str, name: &str) -> String {
    let mock = name
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word == "mock");
    if mock {
        return name_title(name);
    }
    html_title(head)
        .map(|title| title_text(&title))
        .filter(|title| title.split_whitespace().count() >= 2 && !generic(title))
        .unwrap_or_else(|| name_title(name))
}

/// A folder or file name as a title, a trailing `mock` spelt `mock-up`.
fn name_title(name: &str) -> String {
    let readable = title_text(&readable_name(name));
    match readable.strip_suffix(" mock") {
        Some(rest) => format!("{rest} mock-up"),
        None => readable,
    }
}

/// The text of an HTML page's `<title>`.
fn html_title(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let start = lower.find("<title>")? + "<title>".len();
    let end = lower[start..].find("</title>")? + start;
    Some(text[start..end].trim().to_owned())
}

/// The body's answer: the first good paragraph under an answer-like heading, else the first paragraph that opens with
/// an answer label, else the first full sentence under the first heading (see `lead_sentence`). Empty when none fits.
fn body_answer(body: &str) -> String {
    let blocks = blocks(body);
    let mut under = false;
    for block in &blocks {
        match block {
            Block::Heading(heading) => {
                let lower = heading.to_lowercase();
                under = ANSWER_HEADINGS.iter().any(|word| lower.contains(word));
            }
            Block::Para(para) if under => {
                if let Some(answer) = good_para(para) {
                    return answer;
                }
            }
            Block::Para(_) => {}
        }
    }
    for block in &blocks {
        if let Block::Para(para) = block {
            let lower = para.to_lowercase();
            if let Some(label) = ANSWER_LABELS.iter().find(|label| lower.starts_with(*label)) {
                if let Some(answer) = good_para(&para[label.len()..]) {
                    return answer;
                }
            }
        }
    }
    lead_sentence(&blocks).unwrap_or_default()
}

/// The first full sentence of the first paragraph under the body's first heading (of the body's first paragraph when no
/// heading comes first), as the answer. None when that paragraph is a markdown table row, opens with a digit, a quote mark,
/// a bracket, a `<` or a path, when its sentence has fewer than four words, or when the sentence is mostly paths and code.
fn lead_sentence(blocks: &[Block]) -> Option<String> {
    let start = blocks
        .iter()
        .position(|block| matches!(block, Block::Heading(_)))
        .map_or(0, |at| at + 1);
    let raw = blocks[start..].iter().find_map(|block| match block {
        Block::Para(para) => Some(para.trim()),
        Block::Heading(_) => None,
    })?;
    if raw.starts_with('|') || raw.split_whitespace().next()?.contains(['/', '\\', '[']) {
        return None;
    }
    let text = plain(raw);
    let text = text.trim_start();
    if text.starts_with(|c: char| {
        c.is_ascii_digit() || matches!(c, '"' | '\'' | '“' | '‘' | '«' | '<' | '>')
    }) {
        return None;
    }
    let end = text
        .char_indices()
        .find(|&(at, c)| {
            matches!(c, '.' | '!' | '?')
                && text[at + 1..].chars().next().is_none_or(char::is_whitespace)
        })?
        .0;
    let sentence = &text[..=end];
    (sentence.split_whitespace().count() >= 4 && !mostly_noise(sentence))
        .then(|| answer_of_plain(sentence))
        .filter(|answer| !answer.is_empty())
}

/// The answer a paragraph gives when it is good: 40 characters or more, not a table row, not a metadata line
/// (`Playbook:`, `Lane:`, `Date:`, `Source:`, `Paths`, ...), and not mostly paths or ids.
fn good_para(para: &str) -> Option<String> {
    if para.trim_start().starts_with('|') {
        return None;
    }
    let answer = answer_text(para);
    let lower = answer.to_lowercase();
    let metadata = [
        "playbook:",
        "lane:",
        "date:",
        "source:",
        "paths",
        "branch:",
        "commit:",
        "head:",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix));
    (answer.chars().count() >= 40 && !metadata && !mostly_noise(&answer)).then_some(answer)
}

/// The headings and paragraphs of a body, in order. A paragraph is a run of lines between blank lines or headings.
pub fn blocks(body: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut para: Vec<&str> = Vec::new();
    for line in body.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            flush(&mut para, &mut out);
            out.push(Block::Heading(
                line.trim_start_matches('#').trim().to_owned(),
            ));
        } else if line.is_empty() {
            flush(&mut para, &mut out);
        } else {
            para.push(line);
        }
    }
    flush(&mut para, &mut out);
    out
}

fn flush(para: &mut Vec<&str>, out: &mut Vec<Block>) {
    if !para.is_empty() {
        out.push(Block::Para(para.join(" ")));
        para.clear();
    }
}

/// The paragraph of `blocks` that starts with the words `want` (normalised), under the heading `heading` when one
/// matches, else the first such paragraph.
pub fn paragraph_starting(blocks: &[Block], heading: &str, want: &str) -> Option<String> {
    let mut current = String::new();
    let mut first = None;
    for block in blocks {
        match block {
            Block::Heading(text) => current.clone_from(text),
            Block::Para(para) if norm(para).starts_with(want) => {
                if current == heading {
                    return Some(para.clone());
                }
                first.get_or_insert_with(|| para.clone());
            }
            Block::Para(_) => {}
        }
    }
    first
}

/// The day `YYYY-MM-DD` of the local clock for `ms`, or `None` when `ms` is out of range.
fn day_of_ms(ms: u64) -> Option<NaiveDate> {
    let ms = i64::try_from(ms).ok()?;
    Some(
        DateTime::<Utc>::from_timestamp_millis(ms)?
            .with_timezone(&Local)
            .date_naive(),
    )
}

fn date_of_ms(ms: u64) -> String {
    day_of_ms(ms).map_or_else(String::new, |day| day.to_string())
}

/// The epoch milliseconds of `date` at noon in the local zone, or the modified time when it is on that day.
fn at_of(date: &str, modified: u64) -> u64 {
    let Ok(day) = NaiveDate::parse_from_str(date, "%Y-%m-%d") else {
        return modified;
    };
    if day_of_ms(modified) == Some(day) {
        return modified;
    }
    let noon = day
        .and_hms_opt(12, 0, 0)
        .and_then(|noon| Local.from_local_datetime(&noon).earliest());
    noon.and_then(|noon| u64::try_from(noon.timestamp_millis()).ok())
        .unwrap_or(modified)
}

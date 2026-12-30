//! A message being written: its text and the pictures its `[Image #N]` markers name, kept
//! together so that the draft, its history and its undo snapshots cannot drift apart.

use std::sync::Arc;

use frank_types::ImageContent;

/// A picture and the number of the marker that names it. The data is shared, so copying a
/// message copies no picture.
#[derive(Debug, Clone)]
pub struct Picture {
    pub number: usize,
    pub image: Arc<ImageContent>,
}

/// Text and pictures. A picture whose marker the text no longer shows is dormant: it is not
/// sent, but a yank of the cut marker brings it back.
#[derive(Debug, Clone, Default)]
pub struct Message {
    pub lines: Vec<String>,
    pub pictures: Vec<Picture>,
}

impl Message {
    /// A message from a place that keeps pictures without numbers (a queued row, a failed send,
    /// a saved session message): the k-th marker by ascending number names the k-th picture.
    /// A marker past the last picture stays text, and a picture past the last marker gets a
    /// fresh marker at the end.
    pub fn from_images(text: &str, images: Vec<ImageContent>) -> Self {
        let mut numbers = marker_numbers(&mask_file_excerpts(text));
        numbers.truncate(images.len());
        let mut last = marker_numbers(text).pop().unwrap_or(0);
        let mut text = text.to_owned();
        while numbers.len() < images.len() {
            last = last.saturating_add(1);
            numbers.push(last);
            text.push_str(&format!("[Image #{last}]"));
        }
        Self {
            lines: text.split('\n').map(str::to_owned).collect(),
            pictures: numbers
                .into_iter()
                .zip(images)
                .map(|(number, image)| Picture {
                    number,
                    image: Arc::new(image),
                })
                .collect(),
        }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    /// `parts` as one message, `separator` between them, renumbered as `stack` does.
    pub fn joined(parts: Vec<Message>, separator: &str) -> Self {
        let (text, pictures) = stack(parts, &mut Message::default(), separator, 0);
        Self {
            lines: text.split('\n').map(str::to_owned).collect(),
            pictures,
        }
    }

    /// Drops the dormant pictures.
    pub(crate) fn retain_shown(&mut self) {
        let text = self.text();
        self.pictures
            .retain(|picture| text.contains(&format!("[Image #{}]", picture.number)));
    }

    /// The pictures to send, in the order of their markers' numbers. A draft drops its dormant
    /// pictures first, as `take_message` does.
    pub fn into_images(mut self) -> Vec<ImageContent> {
        self.pictures.sort_by_key(|picture| picture.number);
        self.pictures
            .into_iter()
            .map(|picture| Arc::unwrap_or_clone(picture.image))
            .collect()
    }
}

/// The one place that joins messages and renumbers markers: `above` goes on top of `draft`, in
/// order. Each number stands once in the result. A part keeps its numbers unless a part over it
/// already shows one of them; then its colliding and pictured markers move above every number in
/// play, keeping their order. `floor` is the highest number spoken for elsewhere. Renumbers
/// `draft` in place and returns the joined text and pictures of `above`.
pub(crate) fn stack(
    mut above: Vec<Message>,
    draft: &mut Message,
    separator: &str,
    floor: usize,
) -> (String, Vec<Picture>) {
    above.retain(|message| !message.text().trim().is_empty());
    let mut top = above
        .iter()
        .chain([&*draft])
        .flat_map(|message| {
            let recorded = message.pictures.iter().map(|picture| picture.number);
            recorded.chain(marker_numbers(&message.text()))
        })
        .fold(floor, usize::max);
    let mut used: Vec<usize> = Vec::new();
    let mut texts = Vec::with_capacity(above.len());
    let mut pictures = Vec::new();
    for mut message in above {
        message.retain_shown();
        texts.push(settle(&mut message, &mut used, &mut top));
        pictures.append(&mut message.pictures);
    }
    // A deleted paste leaves its record behind, which a marker put above would revive.
    draft.retain_shown();
    let settled = settle(draft, &mut used, &mut top);
    draft.lines = settled.split('\n').map(str::to_owned).collect();
    (texts.join(separator), pictures)
}

/// Renumbers `message` around the numbers `used` over it, adds its own to them, and returns its
/// text.
fn settle(message: &mut Message, used: &mut Vec<usize>, top: &mut usize) -> String {
    let text = message.text();
    let mut numbers = marker_numbers(&mask_file_excerpts(&text));
    if !numbers.iter().any(|number| used.contains(number)) {
        used.extend(numbers);
        return text;
    }
    let pictured = &message.pictures;
    numbers.retain(|n| used.contains(n) || pictured.iter().any(|picture| picture.number == *n));
    let base = top.saturating_add(1);
    *top = top.saturating_add(numbers.len());
    let new_of = |n: usize| numbers.iter().position(|&m| m == n).map(|at| base + at);
    for picture in &mut message.pictures {
        picture.number = new_of(picture.number).unwrap_or(picture.number);
    }
    let text = renumber_markers(&text, new_of);
    used.extend(marker_numbers(&mask_file_excerpts(&text)));
    text
}

/// The distinct canonical `[Image #n]` numbers in `source`, ascending. `[Image #01]` is
/// literal text.
pub(crate) fn marker_numbers(source: &str) -> Vec<usize> {
    let mut found = Vec::new();
    let mut rest = source;
    while let Some(open) = rest.find("[Image #") {
        let after = &rest[open + 8..];
        let Some(close) = after.find(']') else { break };
        match after[..close].parse::<usize>() {
            Ok(n) if n >= 1 && n.to_string() == after[..close] => {
                found.push(n);
                rest = &after[close + 1..];
            }
            _ => rest = after,
        }
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// `source` with each canonical marker that `new_of` maps spelled with its new number. Every other
/// byte stays: markers inside file excerpts, and literal text such as `[Image #01]`.
fn renumber_markers(source: &str, new_of: impl Fn(usize) -> Option<usize>) -> String {
    // The scan reads the mask, the copy reads `source`; both have the same length.
    let masked = mask_file_excerpts(source);
    let mut out = String::with_capacity(source.len());
    let mut done = 0;
    for (open, prefix) in masked.match_indices("[Image #") {
        let digits_at = open + prefix.len();
        let after = &masked[digits_at..];
        let Some(close) = after.find(']') else { break };
        let Ok(number) = after[..close].parse::<usize>() else {
            continue;
        };
        if number.to_string() != after[..close] {
            continue;
        }
        if let Some(new) = new_of(number) {
            out.push_str(&source[done..digits_at]);
            out.push_str(&new.to_string());
            done = digits_at + close;
        }
    }
    out.push_str(&source[done..]);
    out
}

/// Blanks every `<file …>…</file>` block to spaces (newlines kept, same length): excerpt text
/// is file content expanded after image selection ran, so its `[Image #N]` spellings are
/// literal. Expansion prepends wrapped excerpts before the user's prompt, so a block at the
/// head pairs with the LAST closing tag (the content may itself hold a literal `</file>`);
/// a block later in the text is the user's own typing and pairs with the next close, so a
/// literal tag in the prompt never masks the prompt's real markers.
fn mask_file_excerpts(source: &str) -> String {
    let mut bytes = source.as_bytes().to_vec();
    let mut at = 0;
    while let Some(open) = source[at..].find("<file ") {
        let start = at + open;
        let close = if source[..start].trim().is_empty() {
            source[start..].rfind("</file>")
        } else {
            source[start..].find("</file>")
        };
        let Some(end_rel) = close else { break };
        let end = start + end_rel + 7;
        for byte in &mut bytes[start..end] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
        at = end;
    }
    // SAFETY of the result: bytes were spaces/newlines over the original, same length.
    String::from_utf8(bytes).unwrap_or_else(|_| source.to_owned())
}

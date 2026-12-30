use super::composer::{Message, Picture, marker_numbers};
use super::*;
impl ChatState {
    /// Attaches a clipboard image read by `read_clipboard_image` as the next `[Image #N]`.
    pub fn apply_pasted_image(&mut self, image: frank_types::ImageContent) {
        let number = self.next_marker_number();
        self.input.insert_text(&format!("[Image #{number}]"));
        self.input.pictures.push(Picture {
            number,
            image: std::sync::Arc::new(image),
        });
    }

    /// The number the next marker takes: above every number the draft records or shows, and
    /// above those of a queued send still in flight, whose text a failure puts back in the box.
    fn next_marker_number(&self) -> usize {
        let recorded = self.input.pictures.iter().map(|picture| picture.number);
        let shown = self.input.lines().iter();
        let marked = shown.filter_map(|text| marker_numbers(text).pop());
        recorded
            .chain(marked)
            .fold(self.in_flight_marker(), usize::max)
            .saturating_add(1)
    }

    /// The highest marker number of a queued send still in flight, 0 with none.
    fn in_flight_marker(&self) -> usize {
        [&self.steer_sent, &self.follow_sent]
            .into_iter()
            .flatten()
            .filter_map(|message| marker_numbers(&message.text()).pop())
            .max()
            .unwrap_or(0)
    }

    /// Puts `messages` back above what is typed, `separator` between the parts, each with its
    /// pictures. Markers are renumbered where two parts show the same number.
    pub fn put_back(&mut self, messages: Vec<Message>, separator: &str) {
        let floor = self.in_flight_marker();
        self.input.put_back(messages, separator, floor);
    }

    /// Sets the size of a pasted image's transcript card, or `None` to draw no card.
    pub fn set_pasted_image_cards(&mut self, limits: Option<(u16, u16)>) {
        self.pasted_image_cards = limits;
    }

    /// Puts the transcript cards of `images` on the newest user row, the one `push_user` just
    /// pushed. Draws nothing when pasted images are off.
    pub fn attach_pasted_images(&mut self, images: &[frank_types::ImageContent]) {
        let cards = self.pasted_cards(images);
        if let Some(Entry::User { images: shown, .. }) = self.last_row_mut() {
            *shown = cards;
        }
    }

    /// The transcript cards of `images`, empty when pasted images are off. An image that does not
    /// decode has no card, and its `[Image #N]` marker stays in the text.
    pub(super) fn pasted_cards(&self, images: &[frank_types::ImageContent]) -> Vec<PastedImage> {
        let Some((max_cols, max_rows)) = self.pasted_image_cards else {
            return Vec::new();
        };
        images
            .iter()
            .filter_map(|pasted| {
                image::transcript_card(&pasted.data, &pasted.mime_type, max_cols, max_rows)
            })
            .map(|card| PastedImage {
                width: card.width,
                height: card.height,
                bytes: card.bytes,
                mime: card.mime,
                rgb: card.rgb,
                thumb_w: card.thumb_w,
                thumb_h: card.thumb_h,
                kitty_id: frank_tui::kitty_image::next_image_id(),
                png_base64: card.png_base64.into(),
                blob_id: card.blob_id,
            })
            .collect()
    }

    /// Runs `edit` on the draft, also while it is parked behind a picker's query, which stays as it was.
    pub fn edit_draft(&mut self, edit: impl FnOnce(&mut Self)) {
        // `/settings` opens from a typed command, which left the box empty: what it holds is the filter.
        if matches!(self.overlay, Overlay::Settings(_)) {
            self.input.park_beneath();
        }
        let query = self.input.lift_query();
        edit(self);
        if let Some(query) = query {
            self.input.restore_query(query);
        }
    }
}

/// Reads the clipboard's PNG as an image to attach. It blocks on `osascript` and the decode, so
/// the chat calls it on a blocking thread. The pixels go through `read`'s scaler under `read`'s
/// limits, so a screenshot rides at `max_image_dimension` on its longest edge and not at the size
/// of the display it came from; a clipboard image over `max_image_bytes` is refused before it is
/// decoded, and a block still over `max_image_block_bytes` once scaled is refused before it can
/// fail every later turn.
pub fn read_clipboard_image(
    limits: &ReadToolSettings,
) -> Result<frank_types::ImageContent, String> {
    let output = std::process::Command::new("osascript")
        .args(["-e", "the clipboard as «class PNGf»"])
        .output()
        .map_err(|error| format!("clipboard image read failed: {error}"))?;
    if !output.status.success() {
        return Err("clipboard has no PNG image".to_owned());
    }
    let rendered = String::from_utf8(output.stdout).map_err(|error| error.to_string())?;
    let hex = rendered
        .trim()
        .strip_prefix("«data PNGf")
        .and_then(|value| value.strip_suffix('»'))
        .ok_or_else(|| "clipboard did not return PNG data".to_owned())?;
    let (pairs, remainder) = hex.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return Err("clipboard returned malformed PNG data".to_owned());
    }
    if pairs.len() > limits.max_image_bytes {
        return Err(format!(
            "clipboard image is {}, over the {} `read.maxImageBytes` limit",
            format_size(pairs.len()),
            format_size(limits.max_image_bytes)
        ));
    }
    let bytes = pairs
        .iter()
        .map(|pair| {
            let digits = std::str::from_utf8(pair).map_err(|error| error.to_string())?;
            u8::from_str_radix(digits, 16).map_err(|error| error.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let probe = image::probe(&bytes).ok_or_else(|| "clipboard did not hold an image".to_owned())?;
    let attached = image::attach(
        &bytes,
        &probe,
        limits.max_image_dimension,
        limits.max_image_block_bytes,
        limits.jpeg_quality,
    )
    .map_err(|error| format!("cannot attach the clipboard image: {error:#}"))?;
    Ok(frank_types::ImageContent {
        data: attached.data,
        mime_type: attached.mime_type.to_owned(),
    })
}

/// What a Ctrl-V read found on the clipboard: a PNG to attach, or text to paste into the draft.
pub enum Clipboard {
    Image(frank_types::ImageContent),
    Text(String),
}

/// Reads the clipboard's text with `pbpaste`. The command runs with no shell, as `/copy` does.
pub fn read_clipboard_text() -> Result<String, String> {
    let output = std::process::Command::new("pbpaste")
        .output()
        .map_err(|error| format!("cannot start pbpaste: {error}"))?;
    if !output.status.success() {
        return Err(format!("pbpaste exited with {}", output.status));
    }
    String::from_utf8(output.stdout).map_err(|error| error.to_string())
}

/// Picks what a paste attaches: an image wins, then non-empty text, else the image error.
pub fn choose_clipboard(
    image: Result<frank_types::ImageContent, String>,
    text: impl FnOnce() -> Result<String, String>,
) -> Result<Clipboard, String> {
    match image {
        Ok(image) => Ok(Clipboard::Image(image)),
        Err(error) => match text() {
            Ok(text) if !text.is_empty() => Ok(Clipboard::Text(text)),
            _ => Err(error),
        },
    }
}

/// Reads the clipboard for Ctrl-V: an image when it holds one, else its text. It blocks, so the
/// chat calls it on a blocking thread.
pub fn read_clipboard(limits: &ReadToolSettings) -> Result<Clipboard, String> {
    choose_clipboard(read_clipboard_image(limits), read_clipboard_text)
}

use super::*;

/// The text an ANSI-C escape code stands for; anything not an ASCII byte is [`UNKNOWN`].
pub(super) fn code_text(code: u32) -> String {
    match u8::try_from(code) {
        Ok(byte) if byte != 0 && byte.is_ascii() => char::from(byte).to_string(),
        _ => UNKNOWN.to_string(),
    }
}

impl Splitter<'_> {
    /// Up to `max` digits in `radix`, or `None` when there are none.
    pub(super) fn digits(&mut self, radix: u32, max: usize) -> Option<u32> {
        let mut value = None;
        for _ in 0..max {
            let Some(digit) = self.peek().and_then(|c| c.to_digit(radix)) else {
                break;
            };
            self.pos += 1;
            value = Some(value.unwrap_or(0) * radix + digit);
        }
        value
    }
}

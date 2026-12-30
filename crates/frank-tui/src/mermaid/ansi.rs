//! Terminal color modes.

/// Output color mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorMode {
    /// Plain text.
    #[default]
    None,
    /// 16-color ANSI.
    Ansi16,
    /// 256-color xterm palette.
    Ansi256,
    /// 24-bit RGB.
    Truecolor,
    /// HTML `<span>` tags with inline color styles.
    Html,
}

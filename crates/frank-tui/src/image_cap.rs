//! Which image drawing the terminal can take, read once from the environment.
//!
//! The split follows the TypeScript terminal UI's terminal-image module (`detectCapabilitiesFromEnvironment`).

use std::sync::OnceLock;

/// How a pasted image is drawn. `Kitty` names the terminal's graphics protocol: when the card holds
/// PNG bytes, frank-tui::kitty_image paints it with Unicode placeholders, which scroll with the
/// ratatui transcript. `Iterm` stays half-cell: a raw graphics placement would not scroll.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ImageCap {
    Placeholder,
    HalfBlock,
    Kitty,
    Iterm,
}

/// Whether this process runs inside tmux. tmux drops the kitty graphics escapes unless it is set up
/// to pass them through, and a pane inherits `KITTY_WINDOW_ID` from the server's environment, so a
/// pane takes the half-cell drawing.
///
/// `KITTY_WINDOW_ID` is inherited too: a shell in a kitty window that sets `TERM` to a 256-colour
/// name (`xterm-256color`) asked for that terminal, so it is not kitty for the drawing.
fn names_kitty(env: &impl Fn(&str) -> Option<String>, term: &str) -> bool {
    term.contains("kitty") || (env("KITTY_WINDOW_ID").is_some() && !term.contains("256color"))
}
fn in_tmux(env: &impl Fn(&str) -> Option<String>, term: &str) -> bool {
    env("TMUX").is_some() || term.starts_with("tmux")
}

/// The image drawing this process's terminal takes, detected on the first call.
pub fn image_cap() -> ImageCap {
    static CAP: OnceLock<ImageCap> = OnceLock::new();
    *CAP.get_or_init(|| {
        let env = |name: &str| std::env::var(name).ok();
        let term = env("TERM").unwrap_or_default().to_ascii_lowercase();
        let term_program = env("TERM_PROGRAM").unwrap_or_default();
        let colour_term = env("COLORTERM").unwrap_or_default().to_ascii_lowercase();
        if env("ITERM_SESSION_ID").is_some() || term_program.eq_ignore_ascii_case("iTerm.app") {
            ImageCap::Iterm
        } else if !in_tmux(&env, &term) && names_kitty(&env, &term) {
            ImageCap::Kitty
        } else if matches!(colour_term.as_str(), "truecolor" | "24bit") || term.contains("256color")
        {
            ImageCap::HalfBlock
        } else {
            ImageCap::Placeholder
        }
    })
}

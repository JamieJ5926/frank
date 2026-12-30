//! L0 truncation and tokens: the head, tail and middle cuts tool output takes, the byte and
//! character budgets the tools read from `[tools]`, the approximate and exact token counts with
//! their file cache, and the count format the footer, the task card and the side panel print.
//! No Frank dependency, so every crate that prints or cuts text can take it. The `text` module holds
//! the `{name}` template fill and the first non-blank line of a string, `headline` the one line a long
//! message is shown by, and `Running` the count of running lanes and its words.
pub mod format;
pub mod headline;
mod running;
pub mod spark;
pub mod text;
pub mod token_format;
pub mod tokens;
pub mod truncate;

pub use running::Running;

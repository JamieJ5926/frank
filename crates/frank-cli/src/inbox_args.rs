// Source: cd5a1377ec8:crates/frank-cli/src/inbox_args.rs
//! `frank inbox` arguments.
//!
//! The verbs post to and read the decision inbox of the running daemon. Ids are the daemon's, such
//! as `i1`.

use std::time::Duration;

use clap::{Args, Subcommand};

use crate::args::max_time;

#[derive(Debug, Args)]
pub struct InboxArgs {
    #[command(subcommand)]
    pub cmd: InboxCmd,
}

#[derive(Debug, Subcommand)]
pub enum InboxCmd {
    /// Post an item for the user to answer. Prints the posted item.
    Add(Box<AddArgs>),
    /// List the open items, or every item with `--all`.
    List {
        /// Also list the items no longer open: answered, defaulted and dismissed.
        #[arg(long)]
        all: bool,
        /// Print the items as one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Show one item: its options, attachments, answer, replies and mirrors.
    Show {
        /// The item's id, as `list` prints it.
        id: String,
        /// Print the item as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Answer an open item with TEXT: one of its option labels, or free text for a question.
    Answer {
        /// The item's id.
        id: String,
        /// The answer.
        text: String,
        /// Who closed it, such as the chat session or portal device; stored on the item.
        #[arg(long, value_name = "WHO")]
        by: Option<String>,
    },
    /// Reopen an answered item: it is open again, its answer dropped.
    Reopen {
        /// The item's id.
        id: String,
    },
    /// Move an open item's decision time later.
    Defer {
        /// The item's id.
        id: String,
        /// How much later, in the `--decide-by` form. Without it, `inbox.defaultDecideBySecs`.
        #[arg(long = "for", value_name = "DURATION", value_parser = max_time)]
        duration: Option<Duration>,
    },
    /// Dismiss an open item without an answer.
    Dismiss {
        /// The item's id.
        id: String,
    },
    /// Open one attachment of an item with the configured program.
    Open {
        /// The item's id.
        id: String,
        /// The attachment's index, as `show` prints it.
        #[arg(value_name = "N", default_value_t = 0)]
        index: usize,
    },
    /// Post a report item with TEXT after SECS seconds. A pending reminder is saved with its due
    /// time in the inbox file (inbox.json) and survives a daemon restart or reload; one that came
    /// due while the daemon was down arrives soon after start.
    Remind {
        /// Whole seconds until the reminder lands in the inbox.
        secs: u64,
        /// The reminder's title. A title that starts with `-` goes after `--`.
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
}

/// Flags of `frank inbox add`.
#[derive(Debug, Args)]
pub struct AddArgs {
    /// What the item asks for.
    #[arg(
        long,
        value_name = "KIND",
        default_value = "decision",
        value_parser = ["decision", "question", "demo", "report", "setting"]
    )]
    pub kind: String,
    /// The title the list shows.
    #[arg(long, value_name = "TEXT")]
    pub title: String,
    /// The body, the text behind the title.
    #[arg(long, value_name = "TEXT")]
    pub body: Option<String>,
    /// An option the user may pick, as `LABEL` or `LABEL=NOTE`. Repeatable.
    #[arg(long = "option", value_name = "LABEL[=NOTE]")]
    pub options: Vec<String>,
    /// The option taken at the deadline. Without it, the first option.
    #[arg(long, value_name = "LABEL")]
    pub default: Option<String>,
    /// How long the user has: seconds, or a count with an s, m or h suffix. Without it,
    /// `inbox.defaultDecideBySecs`. `24h` is a day.
    #[arg(long = "decide-by", value_name = "DURATION", value_parser = max_time)]
    pub decide_by: Option<Duration>,
    /// Mark the item urgent.
    #[arg(long)]
    pub urgent: bool,
    /// The key that names the item for dedupe.
    #[arg(long, value_name = "KEY")]
    pub key: Option<String>,
    /// The project the item is about.
    #[arg(long, value_name = "NAME")]
    pub project: Option<String>,
    /// A video the item carries. Repeatable.
    #[arg(long, value_name = "PATH")]
    pub video: Vec<String>,
    /// An image the item carries. Repeatable.
    #[arg(long, value_name = "PATH")]
    pub image: Vec<String>,
    /// A file the item carries. Repeatable.
    #[arg(long, value_name = "PATH")]
    pub file: Vec<String>,
    /// Print the item as one JSON object.
    #[arg(long)]
    pub json: bool,
}

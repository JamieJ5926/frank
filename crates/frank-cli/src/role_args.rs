use clap::Subcommand;

use crate::args::{Args, Command};

#[derive(Debug, Subcommand)]
pub enum RoleCmd {
    /// Print a role's resolved spec with each field's source, or with `--loaded` what it loaded.
    Show {
        /// The role folder's name, or `root` for the root seat.
        name: String,
        /// Print the loaded manifest: one row per part with its source, bytes and token count.
        #[arg(long)]
        loaded: bool,
        /// Print the report as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Print one row per seat, `task.panels.reviewer` panel member and `task.presets` model: the level
    /// asked and its source, the level used after the clamp, and the levels offered. Exits 1 when a
    /// row's asked level is not the used one (`asked-not-used` in WARN).
    Table,
    /// Applies a `modelSets` set to `[modelRoles]` in one write per layer file, each copied to
    /// `<name>.bak-<unix seconds>` first. Roles the set does not name keep their rows. A set that
    /// names a model with no usable account is refused before any write.
    Use {
        /// The set to apply, or to preview with `--diff`. Not needed with `--list`.
        name: Option<String>,
        /// Print each set, marking `*` the one whose named rows match the live `[modelRoles]`.
        #[arg(long, conflicts_with_all = ["name", "diff"])]
        list: bool,
        /// Print what applying the set would change, without writing.
        #[arg(long)]
        diff: bool,
    },
    /// Set a role's `modelRoles` row to a catalog model. A level, from `--thinking` or an `id@level` model,
    /// is written to the role's `thinkingLevelsByRole` row in settings. Exits 2 on bad flags, 3 when the
    /// model, role or level is refused or the role does not load after the write.
    Set {
        /// The role folder's name.
        role: String,
        /// A catalog model id: `provider/id`, or a bare id that is unique.
        model: String,
        /// One of off, minimal, low, medium, high, xhigh, max; the model must support it: listed in its thinkingLevelMap when it has one, else on the catalog's default ladder.
        #[arg(long, value_name = "LEVEL")]
        thinking: Option<String>,
        /// The layer file that holds the rows: `global` (~/.frank/agent/settings.toml) or `project`.
        /// Unset: the file that already sets each row, else the global file.
        #[arg(long, value_name = "LAYER", value_parser = ["global", "project"])]
        layer: Option<String>,
        /// Print the diff of the change without writing or backing up.
        #[arg(long)]
        dry_run: bool,
        /// Print the result as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Exchange the `modelRoles` rows of two roles. Both roles must have a row and a folder.
    Swap {
        role_a: String,
        role_b: String,
        /// Print the diff of the change without writing or backing up.
        #[arg(long)]
        dry_run: bool,
        /// Print the result as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Create `<agent-dir>/roles/<name>/` as a copy of `--from`'s folder.
    New {
        name: String,
        /// The role whose folder is copied.
        #[arg(long, value_name = "ROLE")]
        from: String,
        /// Also set the role's `modelRoles` row to this catalog model.
        #[arg(long, value_name = "ID")]
        model: Option<String>,
        /// Replace the front-matter `tools` line with these names, comma-separated.
        #[arg(long, value_name = "A,B", value_delimiter = ',')]
        tools: Option<Vec<String>>,
        /// Replace the front-matter `description` line with this text.
        #[arg(long, value_name = "TEXT")]
        description: Option<String>,
        /// Print the diff of the change without writing or backing up.
        #[arg(long)]
        dry_run: bool,
        /// Print the result as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Copy `<from>`'s role folder to `<to>`. Same as `frank role new <to> --from <from>`.
    Clone {
        from: String,
        to: String,
        /// Print the diff of the change without writing or backing up.
        #[arg(long)]
        dry_run: bool,
        /// Print the result as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Move `<agent-dir>/roles/<name>` into `<agent-dir>/_backups/roles-deleted-<unix seconds>/`. Nothing is deleted.
    Rm {
        name: String,
        /// Print the planned move without moving.
        #[arg(long)]
        dry_run: bool,
        /// Print the result as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// One row per role: its model, its thinkingLevel, the file each came from, and whether it is on.
    List {
        /// Print the rows as one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Switch an agent type on, so Frank may start it.
    On {
        /// The agent type's seat name.
        name: String,
    },
    /// Switch an agent type off again.
    Off {
        /// The agent type's seat name.
        name: String,
    },
}

/// Subcommands of `frank model`.
#[derive(Debug, Subcommand)]
pub enum ModelCmd {
    /// Any other word: refused with the command that shows one model.
    #[command(external_subcommand)]
    Unknown(Vec<String>),
    /// One row per catalog model: its id, provider, context window and cost.
    List {
        /// Print the rows as one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// One model's row: provider, id, context window, max tokens, reasoning, thinking levels and cost.
    Show {
        /// A catalog model id: `provider/id`, or a bare id that is unique.
        id: String,
        /// Print the row as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Set one role's model row (writes modelRoles.<role>, and thinkingLevelsByRole.<role> when `id` carries `@level`)
    Set {
        /// The role folder's name.
        role: String,
        /// A catalog model id: `provider/id`, or a bare id that is unique.
        id: String,
    },
    /// Move every entry naming OLD to NEW in each settings layer (`modelRoles`, `task.panels`, `task.presets`,
    /// `modelSets`, `defaultModel`, `compaction`, ...) and each seat's `model` chain or role.toml. OLD and NEW
    /// are each a model id, an `@alias` or a provider. A provider moves each row it holds to the same model
    /// under NEW; a row no catalog row lines up with is refused and nothing is written.
    Replace {
        /// A model id, an `@alias` or a provider, as the entries spell it.
        old: String,
        /// The model id, `@alias` or provider that takes its place. A model is always written as `provider/id`.
        new: String,
        /// Print the table of rows it would change (place, role, before, after) without writing.
        #[arg(long)]
        dry_run: bool,
    },
}

/// `model replace` skips the answering-daemon probe: its `Setup::load` installs the message hub, and that verb must leave no `$agent/msg`. It prints the floor line alone.
pub(crate) async fn replace_skips_probe_answering(
    args: &Args,
    trust_override: Option<bool>,
) -> Result<Option<u32>, String> {
    if matches!(
        args.command,
        Some(Command::Model {
            cmd: ModelCmd::Replace { .. }
        })
    ) {
        Ok(None)
    } else {
        frank_daemon_control::daemon::answering_daemon(trust_override).await
    }
}

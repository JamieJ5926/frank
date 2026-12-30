use super::*;

/// The `[pretty]` table: how `frank status --pretty` and a bash tool card print. `commands` holds
/// one row per command whose output a tool card prints pretty.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrettySettings {
    pub tool_cards: bool,
    pub spark_samples: usize,
    pub lanes_column: String,
    pub bar_width: usize,
    pub state_colours: String,
    pub commands: BTreeMap<String, PrettyCommand>,
}

/// One `[pretty.commands.<name>]` row: the command text a bash call must contain, and the renderer
/// that prints its output.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrettyCommand {
    #[serde(rename = "match")]
    pub matches: String,
    pub renderer: String,
}

/// The keys one `[pretty.commands.<name>]` row holds, spelled as the settings file spells them.
pub const COMMAND_FIELDS: &[&str] = &["match", "renderer"];

/// The pattern below stops compiling when a field is added to `PrettyCommand` or renamed.
const _: fn(&PrettyCommand) = |row| {
    let PrettyCommand {
        matches: _,
        renderer: _,
    } = row;
};

impl Default for PrettySettings {
    fn default() -> Self {
        Self {
            tool_cards: true,
            spark_samples: 40,
            lanes_column: "lanes".to_owned(),
            bar_width: 20,
            state_colours: "working=32,blocked=33,reviewing=36,PASS=32,FAIL=31,SKIP=33,stalled=31"
                .to_owned(),
            commands: BTreeMap::from([(
                "status".to_owned(),
                PrettyCommand {
                    matches: "frank status".to_owned(),
                    renderer: "status".to_owned(),
                },
            )]),
        }
    }
}

impl PrettySettings {
    /// The SGR code `stateColours` gives a state word, or `None` when it gives the word none.
    pub fn state_sgr(&self, word: &str) -> Option<&str> {
        self.state_colours.split(',').find_map(|pair| {
            let (name, sgr) = pair.split_once('=')?;
            (name.trim() == word).then_some(sgr.trim())
        })
    }
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "pretty.toolCards",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "true",
        doc: "When true, a bash tool call whose command contains a `pretty.commands` row's match exports `FRANK_PRETTY=1`, so frank prints the pretty form into the tool card. Set false to keep the raw stdout.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "pretty.sparkSamples",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "40",
        doc: "Most recent samples of the `pretty.lanesColumn` column of the capacity sampler's `capacity.tsv` that `frank status --pretty` draws as its lanes sparkline.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "pretty.lanesColumn",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "lanes",
        doc: "The `capacity.tsv` column `frank status --pretty` charts as its lanes sparkline. The header names the column; a missing column prints `lanes (no samples)`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "pretty.barWidth",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "20",
        doc: "Cells in a pretty share bar: the width a proportional bar of counts fills, with full blocks for each count's share and the lowest block for the cells left over.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "pretty.stateColours",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "working=32,blocked=33,reviewing=36,PASS=32,FAIL=31,SKIP=33,stalled=31",
        doc: "SGR codes that colour a state word in `frank status --all --pretty` on a terminal, as `word=code` pairs separated by commas. A word not listed is not coloured. Output piped to a file is never coloured.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "pretty.commands",
        category: Category::Tools,
        ty: SettingTy::Table("command"),
        default: "status",
        doc: "Named bash commands a tool card prints pretty. Each `[pretty.commands.<name>]` row takes `match` (text the call's command must contain) and `renderer`. The default matches `frank status` only; a project adds its own rows in its `.frank/settings.toml`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let pretty = settings.get::<PrettySettings>();
    Some(match id {
        "pretty.toolCards" => pretty.tool_cards.to_string(),
        "pretty.sparkSamples" => pretty.spark_samples.to_string(),
        "pretty.lanesColumn" => pretty.lanes_column.clone(),
        "pretty.barWidth" => pretty.bar_width.to_string(),
        "pretty.stateColours" => pretty.state_colours.clone(),
        "pretty.commands" => {
            if pretty.commands.is_empty() {
                "{}".to_owned()
            } else {
                pretty
                    .commands
                    .iter()
                    .map(|(name, row)| format!("{name}={}", row.matches))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        _ => return None,
    })
}

impl Group for PrettySettings {
    type Doc = Settings;
    const KEY: &'static str = "pretty";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Pretty output: `frank status --pretty` and the bash tool card. `commands` rows name the bash
# commands whose output a tool card prints pretty; a row is its name, its match text and its renderer.
toolCards = true
sparkSamples = 40
lanesColumn = "lanes"
barWidth = 20
stateColours = "working=32,blocked=33,reviewing=36,PASS=32,FAIL=31,SKIP=33,stalled=31"

[commands.status]
match = "frank status"
renderer = "status"
"#;
}

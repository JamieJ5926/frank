// `frank orch`, the CLI port of the orchestrate skill's scripts/orch/orch.ts.
// The verb surface, compact lines and --json shapes mirror that file byte
// for byte (frank-orch's store.rs is the store side). The help blocks and the option
// fault texts reproduce what commander prints for the same input, all
// captured from the live script.

use std::collections::HashMap;
use std::process::ExitCode;

use crate::store::{self, Gate, Json, OpenGate, OrchError, Store, count_line, parse_verdict};

/// commander's generated root help, captured from `bun orch.ts --help`.
const ROOT_HELP: &str = "Usage: orch [--store <dir>] [--json] [--force] <command>

Plain-file orchestrate bookkeeping

Options:
  --store <dir>  store directory (or ORCH_STORE) (env: ORCH_STORE)
  --json         print complete rows as JSON (default: false)
  --force        steal an existing store lock (default: false)
  -h, --help     display help for command

Commands:
  init           initialize the store
  unit           manage work units
  ledger         manage verification records
  inbox          manage agent pointers
  gate           manage decision gates
  frontier       manage the stack frontier
  status         render status.md and print a summary
  standing       manage standing orders
";

/// commander's per-group and per-leaf `--help` blocks, keyed by the first
/// usage line; all captured from the live script.
const HELP: &[(&str, &str)] = &[
    ("root", ROOT_HELP),
    (
        "init",
        "Usage: orch init [options]\n\ninitialize the store\n\nOptions:\n  -h, --help  display help for command\n",
    ),
    (
        "unit",
        "Usage: orch unit [options] [command]\n\nmanage work units\n\nOptions:\n  -h, --help          display help for command\n\nCommands:\n  add [options] <id>  add a unit\n  set [options] <id>  update a unit\n  get <id>            get a unit\n  list [options]      list units\n  counts              count units by state\n",
    ),
    (
        "unit add",
        "Usage: orch unit add [options] <id>\n\nadd a unit\n\nOptions:\n  --track <track>  unit track\n  --brief <path>   brief path\n  -h, --help       display help for command\n",
    ),
    (
        "unit set",
        "Usage: orch unit set [options] <id>\n\nupdate a unit\n\nOptions:\n  --state <state>    unit state\n  --branch <branch>  branch name\n  --pr <number>      pull request number\n  --sha <sha>        commit SHA\n  -h, --help         display help for command\n",
    ),
    (
        "unit get",
        "Usage: orch unit get [options] <id>\n\nget a unit\n\nOptions:\n  -h, --help  display help for command\n",
    ),
    (
        "unit list",
        "Usage: orch unit list [options]\n\nlist units\n\nOptions:\n  --state <state>  filter by state\n  --track <track>  filter by track\n  -h, --help       display help for command\n",
    ),
    (
        "unit counts",
        "Usage: orch unit counts [options]\n\ncount units by state\n\nOptions:\n  -h, --help  display help for command\n",
    ),
    (
        "ledger",
        "Usage: orch ledger [options] [command]\n\nmanage verification records\n\nOptions:\n  -h, --help                             display help for command\n\nCommands:\n  record [options] <pr> <sha> <verdict>  record a verification verdict\n  check <pr> <sha>                       check a verification verdict\n  summary                                count verification verdicts\n",
    ),
    (
        "ledger record",
        "Usage: orch ledger record [options] <pr> <sha> <verdict>\n\nrecord a verification verdict\n\nArguments:\n  pr                 pull request number, or - for a unit with no PR\n  sha                commit SHA\n  verdict            verification verdict\n\nOptions:\n  --evidence <path>  evidence path\n  --verifier <name>  verifier name\n  -h, --help         display help for command\n",
    ),
    (
        "ledger check",
        "Usage: orch ledger check [options] <pr> <sha>\n\ncheck a verification verdict\n\nArguments:\n  pr          pull request number, or - for a unit with no PR\n  sha         commit SHA\n\nOptions:\n  -h, --help  display help for command\n",
    ),
    (
        "ledger summary",
        "Usage: orch ledger summary [options]\n\ncount verification verdicts\n\nOptions:\n  -h, --help  display help for command\n",
    ),
    (
        "inbox",
        "Usage: orch inbox [options] [command]\n\nmanage agent pointers\n\nOptions:\n  -h, --help                              display help for command\n\nCommands:\n  push [options] <agent> <unit> <status>  push an inbox pointer\n  drain [options]                         drain inbox pointers\n  count                                   count inbox pointers\n",
    ),
    (
        "inbox push",
        "Usage: orch inbox push [options] <agent> <unit> <status>\n\npush an inbox pointer\n\nOptions:\n  --report <path>  report path\n  -h, --help       display help for command\n",
    ),
    (
        "inbox drain",
        "Usage: orch inbox drain [options]\n\ndrain inbox pointers\n\nOptions:\n  --peek      read without draining (default: false)\n  -h, --help  display help for command\n",
    ),
    (
        "inbox count",
        "Usage: orch inbox count [options]\n\ncount inbox pointers\n\nOptions:\n  -h, --help  display help for command\n",
    ),
    (
        "gate",
        "Usage: orch gate [options] [command]\n\nmanage decision gates\n\nOptions:\n  -h, --help              display help for command\n\nCommands:\n  park [options] <id>     park a decision gate\n  list                    list open decision gates\n  resolve [options] <id>  resolve a decision gate\n",
    ),
    (
        "gate park",
        "Usage: orch gate park [options] <id>\n\npark a decision gate\n\nOptions:\n  --question <question>  gate question\n  --options <options>    gate options\n  --default <answer>     default answer\n  -h, --help             display help for command\n",
    ),
    (
        "gate list",
        "Usage: orch gate list [options]\n\nlist open decision gates\n\nOptions:\n  -h, --help  display help for command\n",
    ),
    (
        "gate resolve",
        "Usage: orch gate resolve [options] <id>\n\nresolve a decision gate\n\nOptions:\n  --answer <answer>  chosen answer\n  -h, --help         display help for command\n",
    ),
    (
        "frontier",
        "Usage: orch frontier [options] [command]\n\nmanage the stack frontier\n\nOptions:\n  -h, --help     display help for command\n\nCommands:\n  set [options]  resolve the pull request base chain and set the frontier\n  show           show the frontier\n",
    ),
    (
        "frontier set",
        "Usage: orch frontier set [options]\n\nresolve the pull request base chain and set the frontier\n\nOptions:\n  --repo <dir>     repository directory (or ORCH_REPO) (env: ORCH_REPO)\n  --forge <forge>  pull request forge (choices: \"gh\", \"origin\", default: \"gh\")\n  --prs <n,...>    optional expected pull request order pin\n  -h, --help       display help for command\n",
    ),
    (
        "frontier show",
        "Usage: orch frontier show [options]\n\nshow the frontier\n\nOptions:\n  -h, --help  display help for command\n",
    ),
    (
        "status",
        "Usage: orch status [options]\n\nrender status.md and print a summary\n\nOptions:\n  -h, --help  display help for command\n",
    ),
    (
        "standing",
        "Usage: orch standing [options] [command]\n\nmanage standing orders\n\nOptions:\n  -h, --help  display help for command\n\nCommands:\n  show        show standing orders\n  add <line>  add a standing order\n",
    ),
    (
        "standing show",
        "Usage: orch standing show [options]\n\nshow standing orders\n\nOptions:\n  -h, --help  display help for command\n",
    ),
    (
        "standing add",
        "Usage: orch standing add [options] <line>\n\nadd a standing order\n\nOptions:\n  -h, --help  display help for command\n",
    ),
];

fn help_entry(key: &str) -> &'static str {
    HELP.iter()
        .find(|(name, _)| *name == key)
        .map(|(_, text)| *text)
        .unwrap_or(ROOT_HELP)
}

/// The parsed root flags. `store` keeps the `--store` value verbatim; the
/// blank value check lives in storeDirectory, exactly where the script puts
/// it.
struct Global {
    json: bool,
    force: bool,
    store: Option<String>,
}

impl Global {
    /// storeDirectory: a blank --store and a blank ORCH_STORE both refuse
    /// here, before any store call.
    fn store_directory(&self) -> Result<String, String> {
        let value = match &self.store {
            Some(value) => value.clone(),
            None => std::env::var("ORCH_STORE").unwrap_or_default(),
        };
        if value.trim().is_empty() {
            Err("set --store <dir> or ORCH_STORE".to_owned())
        } else {
            Ok(value)
        }
    }
}

enum Action {
    Init,
    UnitAdd {
        id: String,
        track: String,
        brief: Option<String>,
    },
    UnitSet {
        id: String,
        state: String,
        branch: Option<String>,
        pr: Option<i64>,
        sha: Option<String>,
    },
    UnitGet {
        id: String,
    },
    UnitList {
        state: Option<String>,
        track: Option<String>,
    },
    UnitCounts,
    LedgerRecord {
        pr: Option<i64>,
        sha: String,
        verdict: String,
        evidence: String,
        verifier: Option<String>,
    },
    LedgerCheck {
        pr: Option<i64>,
        sha: String,
    },
    LedgerSummary,
    InboxPush {
        agent: String,
        unit: String,
        status: String,
        report: Option<String>,
    },
    InboxDrain {
        peek: bool,
    },
    InboxCount,
    GatePark {
        id: String,
        question: String,
        options: String,
        default_answer: String,
    },
    GateList,
    GateResolve {
        id: String,
        answer: String,
    },
    FrontierSet {
        repo: String,
        forge: String,
        prs: Option<Vec<i64>>,
    },
    FrontierShow,
    Status,
    StandingShow,
    StandingAdd {
        line: String,
    },
}

enum Parsed {
    Run(Global, Action),
    /// `--help`: the block prints to stdout, exit 0.
    Help(&'static str),
    /// commander's own faults put a blank line before the help block.
    CommandError(String, &'static str),
    /// UsageError paths run the help straight after the message line.
    UsageError(String, &'static str),
    /// A UserError from a parse hook: `error: <message>` alone, exit 1.
    Fault(String),
}

pub fn run(argv: &[String]) -> ExitCode {
    let mut stdout = String::new();
    let mut stderr = String::new();
    let code = dispatch(argv, &mut stdout, &mut stderr);
    eprint!("{stderr}");
    print!("{stdout}");
    ExitCode::from(code as u8)
}

fn dispatch(argv: &[String], stdout: &mut String, stderr: &mut String) -> i32 {
    match parse(argv) {
        Parsed::Help(text) => {
            stdout.push_str(text);
            0
        }
        Parsed::CommandError(message, help) => {
            stderr.push_str(&format!("error: {message}\n\n{help}"));
            1
        }
        Parsed::UsageError(message, help) => {
            stderr.push_str(&format!("error: {message}\n{help}"));
            1
        }
        Parsed::Fault(message) => {
            stderr.push_str(&format!("error: {message}\n"));
            1
        }
        Parsed::Run(global, action) => execute_global(global, action, stdout, stderr),
    }
}

fn execute_global(global: Global, action: Action, stdout: &mut String, stderr: &mut String) -> i32 {
    let store_name = match global.store_directory() {
        Ok(store_name) => store_name,
        Err(message) => {
            stderr.push_str(&format!("error: {message}\n{ROOT_HELP}"));
            return 1;
        }
    };
    // Store::open only resolves the directory; it cannot fail.
    let mut store = match Store::open(&store_name, global.force) {
        Ok(store) => store,
        Err(error) => return error_exit(error, global.json, stdout, stderr),
    };
    let mut out = String::new();
    match execute(&action, &mut store, global.force) {
        Ok(render) => {
            for line in store.drain_warnings() {
                stderr.push_str(&format!("{line}\n"));
            }
            store.close();
            emit(global.json, &render, &mut out);
            stdout.push_str(&out);
            0
        }
        Err(error) => {
            for line in store.drain_warnings() {
                stderr.push_str(&format!("{line}\n"));
            }
            store.close();
            error_exit(error, global.json, stdout, stderr)
        }
    }
}

/// emit: --json prints JSON.stringify(value, null, 2), else the compact
/// line; a trailing newline lands unless one is already there.
fn emit(json: bool, render: &Render, out: &mut String) {
    let rendered = if json {
        render.json.stringify_indented()
    } else {
        render.compact.clone()
    };
    if rendered.ends_with('\n') {
        out.push_str(&rendered);
    } else {
        out.push_str(&rendered);
        out.push('\n');
    }
}

fn error_exit(error: OrchError, json: bool, stdout: &mut String, stderr: &mut String) -> i32 {
    match error {
        OrchError::NotFound(message, output) => {
            match output {
                // The NOT-VERIFIED output renders on stdout either way.
                Some(value) => {
                    let rendered = if json {
                        value.stringify_indented()
                    } else {
                        message.clone()
                    };
                    if rendered.ends_with('\n') {
                        stdout.push_str(&rendered);
                    } else {
                        stdout.push_str(&rendered);
                        stdout.push('\n');
                    }
                }
                None => stderr.push_str(&format!("error: {message}\n")),
            }
            2
        }
        OrchError::User(message) => {
            stderr.push_str(&format!("error: {message}\n"));
            1
        }
        OrchError::Usage(message) => {
            stderr.push_str(&format!("error: {message}\n{ROOT_HELP}"));
            1
        }
    }
}

/// ---------------------------------------------------------------
/// Parsing: the root scan, then one verb-table lookup per command.
/// ---------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Free,
    /// A boolean flag: it reads no value; `--flag=x` is unknown.
    Flag,
    PositiveInteger,
    PrList,
    ForgeChoice,
}

struct OptSpec {
    long: &'static str,
    value_name: &'static str,
    required: bool,
    shape: Shape,
}

struct Verb {
    /// Empty for the two root-level leaves: `init` and `status`.
    group: &'static str,
    sub: &'static str,
    help_key: &'static str,
    positional: usize,
    /// The positional names, for commander's missing-required-argument
    /// and invalid-value faults.
    arg_names: &'static [&'static str],
    opts: &'static [OptSpec],
    build: Build,
}

type Build = fn(&[String], &HashMap<&'static str, String>) -> Result<Action, BuildFault>;

enum BuildFault {
    /// `command-argument value 'value' is invalid for argument 'name'.`,
    /// leaf help, for a bad positional value.
    Argument {
        name: &'static str,
        value: String,
        message: &'static str,
    },
    /// `error: message` with no help (the verdict parse raises UserError).
    User(String),
}

// One left-to-right walk with a node context: the root accepts its
// options anywhere, hands non-option tokens to the next node, and each
// node's own options are its leaves'. The fault texts and the Did-you-mean
// suggestions follow commander 14, captured from the live script.

fn suggest_similar(word: &str, candidates: &[&'static str]) -> String {
    const MAX_DISTANCE: usize = 3;
    let searching_options = word.starts_with("--");
    if !searching_options {
        // command.js gates the suggestion on a `--` prefix.
        return String::new();
    }
    let word = word.strip_prefix("--").unwrap_or(word);
    let candidates: Vec<&str> = candidates
        .iter()
        .map(|candidate| candidate.strip_prefix("--").unwrap_or(candidate))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut similar: Vec<&str> = Vec::new();
    let mut best_distance = MAX_DISTANCE;
    for candidate in &candidates {
        if candidate.len() <= 1 {
            continue;
        }
        let distance = edit_distance(word, candidate, MAX_DISTANCE);
        let length = word.len().max(candidate.len());
        if (length - distance) as f32 / length as f32 > 0.4 {
            if distance < best_distance {
                best_distance = distance;
                similar = vec![candidate];
            } else if distance == best_distance {
                similar.push(candidate);
            }
        }
    }
    if searching_options {
        let flagged: Vec<String> = similar
            .iter()
            .map(|candidate| format!("--{candidate}"))
            .collect();
        return match flagged.len() {
            0 => String::new(),
            1 => format!("\n(Did you mean {}?)", flagged[0]),
            _ => format!("\n(Did you mean one of {}?)", flagged.join(", ")),
        };
    }
    match similar.len() {
        0 => String::new(),
        1 => format!("\n(Did you mean {similar:?}?)").replace('"', ""),
        _ => format!("\n(Did you mean one of {similar:?}?)"),
    }
}

/// commander's Damerau-Levenshtein distance with an early exit.
fn edit_distance(a: &str, b: &str, max_distance: usize) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max_distance {
        return a.len().max(b.len());
    }
    let mut rows: Vec<Vec<usize>> = (0..=a.len())
        .map(|i| {
            let mut row = vec![0usize; b.len() + 1];
            row[0] = i;
            row
        })
        .collect();
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for j in 1..=b.len() {
        for i in 1..=a.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j] + 1).min(rows[i][j - 1] + 1);
            best = best.min(rows[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

fn known_options(verb: Option<&Verb>) -> Vec<&'static str> {
    // commander collects candidates from the node and every ancestor.
    let mut candidates = vec!["--help", "--store", "--json", "--force"];
    if let Some(verb) = verb {
        candidates.extend(verb.opts.iter().map(|spec| spec.long_str()));
    }
    candidates
}

impl OptSpec {
    fn long_str(&self) -> &'static str {
        // The long spelling with its dashes, as commander lists candidates.
        match self.long {
            "peek" => "--peek",
            "track" => "--track",
            "brief" => "--brief",
            "state" => "--state",
            "branch" => "--branch",
            "pr" => "--pr",
            "sha" => "--sha",
            "evidence" => "--evidence",
            "verifier" => "--verifier",
            "report" => "--report",
            "question" => "--question",
            "options" => "--options",
            "default" => "--default",
            "answer" => "--answer",
            "repo" => "--repo",
            "forge" => "--forge",
            "prs" => "--prs",
            "body" => "--body",
            other => other,
        }
    }
}

fn parse(argv: &[String]) -> Parsed {
    let mut global = Global {
        json: false,
        force: false,
        store: None,
    };
    let mut index = 0;
    let mut phase = Phase::Root;
    let mut only_positional = false;
    let mut group = "";
    let mut verb: Option<&'static Verb> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut values: HashMap<&'static str, String> = HashMap::new();
    while index < argv.len() {
        let token = &argv[index];
        if only_positional {
            if verb.is_some() {
                positional.push(token.clone());
            } else {
                return Parsed::CommandError(
                    too_many(group, positional.len() + 1, 0),
                    help_for(group, verb),
                );
            }
            index += 1;
            continue;
        }
        if token == "--" {
            only_positional = true;
            index += 1;
            continue;
        }
        if token == "-h" || token == "--help" {
            return Parsed::Help(match phase {
                Phase::Root => ROOT_HELP,
                Phase::Group => help_entry(group),
                Phase::Leaf => help_entry(verb.map(|verb| verb.help_key).unwrap_or("root")),
            });
        }
        if token == "--json" {
            global.json = true;
            index += 1;
            continue;
        }
        if token == "--force" {
            global.force = true;
            index += 1;
            continue;
        }
        if let Some(value) = token.strip_prefix("--store=") {
            global.store = Some(value.to_owned());
            index += 1;
            continue;
        }
        if token == "--store" {
            match argv.get(index + 1) {
                Some(value) => {
                    global.store = Some(value.clone());
                    index += 2;
                }
                None => {
                    return Parsed::CommandError(
                        "option '--store <dir>' argument missing".to_owned(),
                        ROOT_HELP,
                    );
                }
            }
            continue;
        }
        if token.starts_with("--") || (token.starts_with('-') && token.len() > 1) {
            match phase {
                Phase::Root | Phase::Group => {
                    let candidates = known_options(None);
                    let suggestion = suggest_similar(token, &candidates);
                    return Parsed::CommandError(
                        format!("unknown option '{token}'{suggestion}"),
                        help_for(group, verb),
                    );
                }
                Phase::Leaf => {
                    return match scan_option(
                        &argv[index..],
                        verb.unwrap_or_else(root_marker),
                        &mut values,
                        &mut index,
                    ) {
                        Ok(()) => {
                            index += 1;
                            continue;
                        }
                        Err(fault) => Parsed::CommandError(fault, help_for(group, verb)),
                    };
                }
            }
        }
        // A non-option token: dispatch or positional.
        match phase {
            Phase::Root => match token.as_str() {
                "init" => {
                    verb = Some(root_marker());
                    phase = Phase::Leaf;
                }
                "status" => {
                    verb = Some(status_verb());
                    phase = Phase::Leaf;
                }
                "unit" | "ledger" | "inbox" | "gate" | "frontier" | "standing" => {
                    group = leak(token.as_str());
                    phase = Phase::Group;
                }
                _ => {
                    return Parsed::CommandError(
                        too_many("", 1 + remaining_root_options(&argv[index + 1..]), 0),
                        ROOT_HELP,
                    );
                }
            },
            Phase::Group => match VERBS
                .iter()
                .find(|candidate| candidate.group == group && candidate.sub == token)
            {
                Some(found) => {
                    verb = Some(found);
                    phase = Phase::Leaf;
                }
                None => {
                    let remaining = 1 + remaining_root_options(&argv[index + 1..]);
                    return Parsed::CommandError(too_many(group, remaining, 0), help_entry(group));
                }
            },
            Phase::Leaf => {
                positional.push(token.clone());
            }
        }
        index += 1;
    }
    match phase {
        Phase::Root => no_command(global),
        Phase::Group => no_command(global),
        Phase::Leaf => {
            let verb = verb.unwrap_or_else(root_marker);
            finish_leaf(verb, positional, values, global)
        }
    }
}

const GROUPS: [&str; 6] = ["unit", "ledger", "inbox", "gate", "frontier", "standing"];

fn leak(token: &str) -> &'static str {
    for name in GROUPS {
        if name == token {
            return name;
        }
    }
    unreachable!("only the six group names dispatch here")
}

#[derive(PartialEq)]
enum Phase {
    Root,
    Group,
    Leaf,
}

fn help_for(group: &str, verb: Option<&Verb>) -> &'static str {
    match verb {
        Some(verb) => help_entry(verb.help_key),
        None if group.is_empty() => ROOT_HELP,
        None => help_entry(group),
    }
}

fn too_many(group: &str, got: usize, expected: usize) -> String {
    let plural = if expected == 1 {
        "argument"
    } else {
        "arguments"
    };
    if group.is_empty() {
        format!("too many arguments. Expected {expected} {plural} but got {got}.")
    } else {
        format!("too many arguments for '{group}'. Expected {expected} {plural} but got {got}.")
    }
}

/// One `--option` token inside a leaf: reads its value, validates the
/// shape, and stores it. The `--flag=x` form on a flag is unknown.
/// The tokens the root owns, which the leaf never reads as a value.
fn root_option(token: &str) -> bool {
    token == "--json" || token == "--force" || token == "--store" || token.starts_with("--store=")
}

/// commander counts the remaining arguments for the excess-argument fault;
/// the root options it consumed do not count.
fn remaining_root_options(rest: &[String]) -> usize {
    rest.iter().filter(|token| !root_option(token)).count()
}

fn scan_option(
    rest: &[String],
    verb: &Verb,
    values: &mut HashMap<&'static str, String>,
    index: &mut usize,
) -> Result<(), String> {
    let token = &rest[0];
    let (name, inline) = match token
        .strip_prefix("--")
        .and_then(|name| name.split_once('='))
    {
        Some((head, value)) => (&token[..head.len() + 2], Some(value.to_owned())),
        None => (token.as_str(), None),
    };
    let Some(spec) = verb.opts.iter().find(|spec| spec.long_str() == name) else {
        let candidates = known_options(Some(verb));
        let suggestion = suggest_similar(token, &candidates);
        return Err(format!("unknown option '{token}'{suggestion}"));
    };
    if spec.shape == Shape::Flag {
        if inline.is_some() {
            let candidates = known_options(Some(verb));
            let suggestion = suggest_similar(token, &candidates);
            return Err(format!("unknown option '{token}'{suggestion}"));
        }
        values.insert(spec.long, String::new());
        return Ok(());
    }
    let value = match inline {
        Some(value) => value,
        // A root-owned token is not the value: commander's root pass
        // removed it before the leaf reads one.
        None => match rest.get(1) {
            Some(next) if !root_option(next) => {
                *index += 1;
                next.clone()
            }
            _ => {
                return Err(format!(
                    "option '--{} <{}>' argument missing",
                    spec.long, spec.value_name
                ));
            }
        },
    };
    validate_shape(spec, &value)?;
    values.insert(spec.long, value);
    Ok(())
}

fn no_command(global: Global) -> Parsed {
    match global.store_directory() {
        Ok(_) => Parsed::UsageError("a valid command is required".to_owned(), ROOT_HELP),
        Err(message) => Parsed::UsageError(message, ROOT_HELP),
    }
}

fn root_marker() -> &'static Verb {
    static INIT: std::sync::OnceLock<Verb> = std::sync::OnceLock::new();
    INIT.get_or_init(|| Verb {
        group: "",
        sub: "init",
        help_key: "init",
        positional: 0,
        arg_names: &[],
        opts: NO_OPTS,
        build: build_init,
    })
}

fn status_verb() -> &'static Verb {
    static STATUS: std::sync::OnceLock<Verb> = std::sync::OnceLock::new();
    STATUS.get_or_init(|| Verb {
        group: "status",
        sub: "status",
        help_key: "status",
        positional: 0,
        arg_names: &[],
        opts: NO_OPTS,
        build: build_status,
    })
}

/// The leaf's last checks: required options, positional count and the
/// invalid-value fault texts, then the action build.
fn finish_leaf(
    verb: &Verb,
    positional: Vec<String>,
    values: HashMap<&'static str, String>,
    global: Global,
) -> Parsed {
    for spec in verb.opts.iter().filter(|spec| spec.required) {
        if !values.contains_key(spec.long) {
            return Parsed::CommandError(
                format!(
                    "required option '--{} <{}>' not specified",
                    spec.long, spec.value_name
                ),
                help_entry(verb.help_key),
            );
        }
    }
    if positional.len() < verb.positional {
        let name = verb
            .arg_names
            .get(positional.len())
            .copied()
            .unwrap_or("argument");
        return Parsed::CommandError(
            format!("missing required argument '{name}'"),
            help_entry(verb.help_key),
        );
    }
    if positional.len() > verb.positional {
        return Parsed::CommandError(
            format!(
                "too many arguments for '{}'. Expected {} {} but got {}.",
                verb.sub,
                verb.positional,
                if verb.positional == 1 {
                    "argument"
                } else {
                    "arguments"
                },
                positional.len()
            ),
            help_entry(verb.help_key),
        );
    }
    match (verb.build)(&positional, &values) {
        Ok(action) => Parsed::Run(global, action),
        Err(BuildFault::Argument {
            name,
            value,
            message,
        }) => Parsed::CommandError(
            format!("command-argument value '{value}' is invalid for argument '{name}'. {message}"),
            help_entry(verb.help_key),
        ),
        Err(BuildFault::User(message)) => Parsed::Fault(message),
    }
}

fn option_fault(spec: &OptSpec, value: &str, message: &str) -> String {
    format!(
        "option '--{} <{}>' argument '{value}' is invalid. {message}",
        spec.long, spec.value_name
    )
}

fn validate_shape(spec: &OptSpec, value: &str) -> Result<(), String> {
    match spec.shape {
        Shape::Free | Shape::Flag => Ok(()),
        Shape::PositiveInteger => positive_int_token(value)
            .map(|_| ())
            .map_err(|_| option_fault(spec, value, "must be a positive integer")),
        Shape::PrList => parse_pr_list(value)
            .map(|_| ())
            .map_err(|message| option_fault(spec, value, message)),
        Shape::ForgeChoice => match value {
            "gh" | "origin" => Ok(()),
            _ => Err(option_fault(spec, value, "Allowed choices are gh, origin.")),
        },
    }
}

fn positive_int_token(value: &str) -> Result<i64, ()> {
    let digits = !value.is_empty()
        && value.starts_with(|character: char| character.is_ascii_digit() && character != '0')
        && value.bytes().all(|byte| byte.is_ascii_digit());
    digits
        .then(|| value.parse::<i64>().ok())
        .flatten()
        .ok_or(())
}

/// A ledger pr: a PR number, or `-` for a unit that lands straight to master with no PR. `None` is that unit.
fn ledger_pr_token(value: &str) -> Result<Option<i64>, ()> {
    if value == "-" {
        Ok(None)
    } else {
        positive_int_token(value).map(Some)
    }
}

fn parse_pr_list(value: &str) -> Result<Vec<i64>, &'static str> {
    if value.split(',').any(|part| part.is_empty()) {
        return Err("requires a comma-separated PR list");
    }
    value
        .split(',')
        .map(|part| positive_int_token(part).map_err(|_| "must be a positive integer"))
        .collect()
}

fn build_init(
    _positional: &[String],
    _values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::Init)
}

fn build_status(
    _positional: &[String],
    _values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::Status)
}

fn build_unit_add(
    positional: &[String],
    values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    // A relative brief is the caller's path: resolve it here, as --store is, so the row keeps it.
    let brief = values.get("brief").map(|brief| {
        if brief.trim().is_empty() {
            brief.clone()
        } else {
            store::join_resolve(brief).to_string_lossy().into_owned()
        }
    });
    Ok(Action::UnitAdd {
        id: positional[0].clone(),
        track: values.get("track").cloned().unwrap_or_default(),
        brief,
    })
}

fn build_unit_set(
    positional: &[String],
    values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::UnitSet {
        id: positional[0].clone(),
        state: values.get("state").cloned().unwrap_or_default(),
        branch: values.get("branch").cloned(),
        pr: values
            .get("pr")
            .cloned()
            .and_then(|value| value.parse().ok()),
        sha: values.get("sha").cloned(),
    })
}

fn build_unit_get(
    positional: &[String],
    _values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::UnitGet {
        id: positional[0].clone(),
    })
}

fn build_unit_list(
    _positional: &[String],
    values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::UnitList {
        state: values.get("state").cloned(),
        track: values.get("track").cloned(),
    })
}

fn build_unit_counts(
    _positional: &[String],
    _values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::UnitCounts)
}

fn build_ledger_record(
    positional: &[String],
    values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::LedgerRecord {
        pr: ledger_pr_token(&positional[0]).map_err(|_| BuildFault::Argument {
            name: "pr",
            value: positional[0].clone(),
            message: "must be a positive integer or -",
        })?,
        sha: positional[1].clone(),
        verdict: match parse_verdict(&positional[2]) {
            Ok(verdict) => verdict,
            Err(OrchError::User(message)) => {
                return Err(BuildFault::User(message));
            }
            Err(_) => unreachable!(),
        },
        evidence: values.get("evidence").cloned().unwrap_or_default(),
        verifier: values.get("verifier").cloned(),
    })
}

fn build_ledger_check(
    positional: &[String],
    _values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::LedgerCheck {
        pr: ledger_pr_token(&positional[0]).map_err(|_| BuildFault::Argument {
            name: "pr",
            value: positional[0].clone(),
            message: "must be a positive integer or -",
        })?,
        sha: positional[1].clone(),
    })
}

fn build_ledger_summary(
    _positional: &[String],
    _values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::LedgerSummary)
}

fn build_inbox_push(
    positional: &[String],
    values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::InboxPush {
        agent: positional[0].clone(),
        unit: positional[1].clone(),
        status: positional[2].clone(),
        report: values.get("report").cloned(),
    })
}

fn build_inbox_drain(
    _positional: &[String],
    values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::InboxDrain {
        peek: values.contains_key("peek"),
    })
}

fn build_inbox_count(
    _positional: &[String],
    _values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::InboxCount)
}

fn build_gate_park(
    positional: &[String],
    values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::GatePark {
        id: positional[0].clone(),
        question: values.get("question").cloned().unwrap_or_default(),
        options: values.get("options").cloned().unwrap_or_default(),
        default_answer: values.get("default").cloned().unwrap_or_default(),
    })
}

fn build_gate_list(
    _positional: &[String],
    _values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::GateList)
}

fn build_gate_resolve(
    positional: &[String],
    values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::GateResolve {
        id: positional[0].clone(),
        answer: values.get("answer").cloned().unwrap_or_default(),
    })
}

fn build_frontier_set(
    _positional: &[String],
    values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::FrontierSet {
        repo: values
            .get("repo")
            .cloned()
            .or_else(|| std::env::var("ORCH_REPO").ok())
            .unwrap_or_default(),
        forge: values
            .get("forge")
            .cloned()
            .unwrap_or_else(|| "gh".to_owned()),
        prs: values
            .get("prs")
            .cloned()
            .map(|value| parse_pr_list(&value).unwrap_or_default()),
    })
}

fn build_frontier_show(
    _positional: &[String],
    _values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::FrontierShow)
}

fn build_standing_show(
    _positional: &[String],
    _values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::StandingShow)
}

fn build_standing_add(
    positional: &[String],
    _values: &HashMap<&'static str, String>,
) -> Result<Action, BuildFault> {
    Ok(Action::StandingAdd {
        line: positional[0].clone(),
    })
}

const NO_OPTS: &[OptSpec] = &[];

const UNIT_LIST_OPTS: &[OptSpec] = &[
    OptSpec {
        long: "state",
        value_name: "state",
        required: false,
        shape: Shape::Free,
    },
    OptSpec {
        long: "track",
        value_name: "track",
        required: false,
        shape: Shape::Free,
    },
];

const INBOX_DRAIN_OPTS: &[OptSpec] = &[OptSpec {
    long: "peek",
    value_name: "",
    required: false,
    shape: Shape::Flag,
}];

const UNIT_ADD_OPTS: &[OptSpec] = &[
    OptSpec {
        long: "track",
        value_name: "track",
        required: true,
        shape: Shape::Free,
    },
    OptSpec {
        long: "brief",
        value_name: "path",
        required: false,
        shape: Shape::Free,
    },
];

const UNIT_SET_OPTS: &[OptSpec] = &[
    OptSpec {
        long: "state",
        value_name: "state",
        required: true,
        shape: Shape::Free,
    },
    OptSpec {
        long: "branch",
        value_name: "branch",
        required: false,
        shape: Shape::Free,
    },
    OptSpec {
        long: "pr",
        value_name: "number",
        required: false,
        shape: Shape::PositiveInteger,
    },
    OptSpec {
        long: "sha",
        value_name: "sha",
        required: false,
        shape: Shape::Free,
    },
];

const LEDGER_RECORD_OPTS: &[OptSpec] = &[
    OptSpec {
        long: "evidence",
        value_name: "path",
        required: true,
        shape: Shape::Free,
    },
    OptSpec {
        long: "verifier",
        value_name: "name",
        required: false,
        shape: Shape::Free,
    },
];

const INBOX_PUSH_OPTS: &[OptSpec] = &[OptSpec {
    long: "report",
    value_name: "path",
    required: false,
    shape: Shape::Free,
}];

const GATE_PARK_OPTS: &[OptSpec] = &[
    OptSpec {
        long: "question",
        value_name: "question",
        required: true,
        shape: Shape::Free,
    },
    OptSpec {
        long: "options",
        value_name: "options",
        required: true,
        shape: Shape::Free,
    },
    OptSpec {
        long: "default",
        value_name: "answer",
        required: true,
        shape: Shape::Free,
    },
];

const GATE_RESOLVE_OPTS: &[OptSpec] = &[OptSpec {
    long: "answer",
    value_name: "answer",
    required: true,
    shape: Shape::Free,
}];

const FRONTIER_SET_OPTS: &[OptSpec] = &[
    OptSpec {
        long: "repo",
        value_name: "dir",
        required: false,
        shape: Shape::Free,
    },
    OptSpec {
        long: "forge",
        value_name: "forge",
        required: false,
        shape: Shape::ForgeChoice,
    },
    OptSpec {
        long: "prs",
        value_name: "n,...",
        required: false,
        shape: Shape::PrList,
    },
];

const VERBS: &[Verb] = &[
    Verb {
        group: "unit",
        sub: "add",
        help_key: "unit add",
        positional: 1,
        arg_names: &["id"],
        opts: UNIT_ADD_OPTS,
        build: build_unit_add,
    },
    Verb {
        group: "unit",
        sub: "set",
        help_key: "unit set",
        positional: 1,
        arg_names: &["id"],
        opts: UNIT_SET_OPTS,
        build: build_unit_set,
    },
    Verb {
        group: "unit",
        sub: "get",
        help_key: "unit get",
        positional: 1,
        arg_names: &["id"],
        opts: NO_OPTS,
        build: build_unit_get,
    },
    Verb {
        group: "unit",
        sub: "list",
        help_key: "unit list",
        positional: 0,
        arg_names: &[],
        opts: UNIT_LIST_OPTS,
        build: build_unit_list,
    },
    Verb {
        group: "unit",
        sub: "counts",
        help_key: "unit counts",
        positional: 0,
        arg_names: &[],
        opts: NO_OPTS,
        build: build_unit_counts,
    },
    Verb {
        group: "ledger",
        sub: "record",
        help_key: "ledger record",
        positional: 3,
        arg_names: &["pr", "sha", "verdict"],
        opts: LEDGER_RECORD_OPTS,
        build: build_ledger_record,
    },
    Verb {
        group: "ledger",
        sub: "check",
        help_key: "ledger check",
        positional: 2,
        arg_names: &["pr", "sha"],
        opts: NO_OPTS,
        build: build_ledger_check,
    },
    Verb {
        group: "ledger",
        sub: "summary",
        help_key: "ledger summary",
        positional: 0,
        arg_names: &[],
        opts: NO_OPTS,
        build: build_ledger_summary,
    },
    Verb {
        group: "inbox",
        sub: "push",
        help_key: "inbox push",
        positional: 3,
        arg_names: &["agent", "unit", "status"],
        opts: INBOX_PUSH_OPTS,
        build: build_inbox_push,
    },
    Verb {
        group: "inbox",
        sub: "drain",
        help_key: "inbox drain",
        positional: 0,
        arg_names: &[],
        opts: INBOX_DRAIN_OPTS,
        build: build_inbox_drain,
    },
    Verb {
        group: "inbox",
        sub: "count",
        help_key: "inbox count",
        positional: 0,
        arg_names: &[],
        opts: NO_OPTS,
        build: build_inbox_count,
    },
    Verb {
        group: "gate",
        sub: "park",
        help_key: "gate park",
        positional: 1,
        arg_names: &["id"],
        opts: GATE_PARK_OPTS,
        build: build_gate_park,
    },
    Verb {
        group: "gate",
        sub: "list",
        help_key: "gate list",
        positional: 0,
        arg_names: &[],
        opts: NO_OPTS,
        build: build_gate_list,
    },
    Verb {
        group: "gate",
        sub: "resolve",
        help_key: "gate resolve",
        positional: 1,
        arg_names: &["id"],
        opts: GATE_RESOLVE_OPTS,
        build: build_gate_resolve,
    },
    Verb {
        group: "frontier",
        sub: "set",
        help_key: "frontier set",
        positional: 0,
        arg_names: &["id"],
        opts: FRONTIER_SET_OPTS,
        build: build_frontier_set,
    },
    Verb {
        group: "frontier",
        sub: "show",
        help_key: "frontier show",
        positional: 0,
        arg_names: &[],
        opts: NO_OPTS,
        build: build_frontier_show,
    },
    Verb {
        group: "standing",
        sub: "show",
        help_key: "standing show",
        positional: 0,
        arg_names: &[],
        opts: NO_OPTS,
        build: build_standing_show,
    },
    Verb {
        group: "standing",
        sub: "add",
        help_key: "standing add",
        positional: 1,
        arg_names: &["line"],
        opts: NO_OPTS,
        build: build_standing_add,
    },
];

/// Execution: each verb's compact line and --json value follow the
/// script's emit layer.
struct Render {
    compact: String,
    json: Json,
}

fn unit_line(unit: &store::Unit) -> String {
    [
        unit.id.as_str(),
        unit.track.as_str(),
        unit.state.as_str(),
        unit.branch.as_str(),
        unit.pr.as_str(),
        unit.sha.as_str(),
        unit.brief.as_str(),
        unit.note.as_str(),
    ]
    .join("\t")
}

fn pointer_line(pointer: &store::InboxPointer) -> String {
    [
        pointer.ts.as_str(),
        pointer.agent.as_str(),
        pointer.unit.as_str(),
        pointer.status.as_str(),
        pointer.report.as_str(),
    ]
    .join("\t")
}

fn gate_line(gate: &OpenGate) -> String {
    [
        gate.id.as_str(),
        gate.question.as_str(),
        gate.options.as_str(),
        gate.default_answer.as_str(),
    ]
    .join("\t")
}

fn frontier_line(value: &store::Frontier) -> String {
    let prs = if value.prs.is_empty() {
        "none".to_owned()
    } else {
        value
            .prs
            .iter()
            .map(|row| {
                format!(
                    "{}#{}@{}:{}",
                    row.branches,
                    row.pr,
                    row.sha,
                    row.state.label()
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "generation={} prs={prs} lowest-unmerged={}",
        value.generation,
        value
            .lowest_unmerged
            .map(|pr| pr.to_string())
            .unwrap_or_else(|| "none".to_owned())
    )
}

/// compactRows: `limit` rows before `... N more; use --json`.
fn compact_rows(rows: &[String], limit: Option<usize>, empty: &str) -> String {
    if rows.is_empty() {
        return empty.to_owned();
    }
    let mut lines: Vec<String> = match limit {
        Some(limit) => rows.iter().take(limit).cloned().collect(),
        None => rows.to_vec(),
    };
    if limit.is_some_and(|limit| rows.len() > limit) {
        lines.push(format!(
            "... {} more; use --json",
            rows.len() - limit.unwrap_or(0)
        ));
    }
    lines.join("\n")
}

/// statusLines: the three summary lines.
fn status_lines(report: &store::StatusReport) -> String {
    let summary = &report.summary;
    let visible = summary
        .open_gate_ids
        .iter()
        .take(4)
        .cloned()
        .collect::<Vec<_>>();
    let more = if summary.open_gate_ids.len() > 4 {
        format!(",+{} more", summary.open_gate_ids.len() - 4)
    } else {
        String::new()
    };
    let ids = if visible.is_empty() {
        String::new()
    } else {
        format!("; ids={}{more}", visible.join(","))
    };
    [
        format!(
            "counts: units={}; states={}; ledger={}",
            report.units.len(),
            count_line(&summary.unit_states),
            count_line(&summary.ledger_verdicts)
        ),
        format!("changed: {}", report.changed),
        format!("gates open: {}{ids}", summary.open_gate_ids.len()),
    ]
    .join("\n")
}

fn execute(action: &Action, store: &mut Store, force: bool) -> store::StoreResult<Render> {
    match action {
        Action::Init => {
            let store_root = store.init()?;
            Ok(Render {
                compact: format!("initialized {}", store_root.to_string_lossy()),
                json: Json::Obj(vec![(
                    "store".into(),
                    Json::Str(store_root.to_string_lossy().into_owned()),
                )]),
            })
        }
        Action::UnitAdd { id, track, brief } => {
            let row = store.unit_add(id, track, brief.as_deref())?;
            Ok(Render {
                compact: unit_line(&row),
                json: Json::unit(&row),
            })
        }
        Action::UnitSet {
            id,
            state,
            branch,
            pr,
            sha,
        } => {
            let row = store.unit_set(id, state, branch.as_deref(), *pr, sha.as_deref(), force)?;
            Ok(Render {
                compact: unit_line(&row),
                json: Json::unit(&row),
            })
        }
        Action::UnitGet { id } => {
            let row = store.unit_get(id)?;
            Ok(Render {
                compact: unit_line(&row),
                json: Json::unit(&row),
            })
        }
        Action::UnitList { state, track } => {
            let rows = store.unit_list(state.as_deref(), track.as_deref())?;
            Ok(Render {
                compact: compact_rows(
                    &rows.iter().map(unit_line).collect::<Vec<_>>(),
                    None,
                    "(no units)",
                ),
                json: Json::Arr(rows.iter().map(Json::unit).collect()),
            })
        }
        Action::UnitCounts => {
            let counts = store.unit_counts()?;
            Ok(Render {
                compact: count_line(&counts),
                json: Json::counts(&counts),
            })
        }
        Action::LedgerRecord {
            pr,
            sha,
            verdict,
            evidence,
            verifier,
        } => {
            let verdict = parse_verdict(verdict)?;
            let row = store.ledger_record(*pr, sha, &verdict, evidence, verifier.as_deref())?;
            Ok(Render {
                compact: format!("{}\t{}\t{}", row.pr, row.sha, row.verdict),
                json: Json::ledger(&row),
            })
        }
        Action::LedgerCheck { pr, sha } => {
            let row = store.ledger_check(*pr, sha)?;
            Ok(Render {
                compact: row.verdict.clone(),
                json: Json::ledger(&row),
            })
        }
        Action::LedgerSummary => {
            let counts = store.ledger_summary()?;
            Ok(Render {
                compact: count_line(&counts),
                json: Json::counts(&counts),
            })
        }
        Action::InboxPush {
            agent,
            unit,
            status,
            report,
        } => {
            let result = store.inbox_push(agent, unit, status, report.as_deref())?;
            Ok(Render {
                compact: format!(
                    "{}\t{}\t{}",
                    result.pointer.unit, result.pointer.status, result.filename
                ),
                json: Json::pointer(&result.pointer),
            })
        }
        Action::InboxDrain { peek } => {
            let rows = if *peek {
                store.inbox_peek()?
            } else {
                store.inbox_drain()?
            };
            Ok(Render {
                compact: compact_rows(
                    &rows.iter().map(pointer_line).collect::<Vec<_>>(),
                    None,
                    "(empty)",
                ),
                json: Json::Arr(rows.iter().map(Json::pointer).collect()),
            })
        }
        Action::InboxCount => {
            let count = store.inbox_count()?;
            Ok(Render {
                compact: count.to_string(),
                json: Json::Obj(vec![("count".into(), Json::Int(count))]),
            })
        }
        Action::GatePark {
            id,
            question,
            options,
            default_answer,
        } => {
            let gate = store.gate_park(id, question, options, default_answer)?;
            Ok(Render {
                compact: format!("{}\topen", gate.id),
                json: Json::gate(&Gate::Open(gate)),
            })
        }
        Action::GateList => {
            let rows = store.gate_list()?;
            Ok(Render {
                compact: compact_rows(
                    &rows.iter().map(gate_line).collect::<Vec<_>>(),
                    Some(4),
                    "(no open gates)",
                ),
                json: Json::Arr(
                    rows.iter()
                        .map(|gate| Json::gate(&Gate::Open(gate.clone())))
                        .collect(),
                ),
            })
        }
        Action::GateResolve { id, answer } => {
            let gate = store.gate_resolve(id, answer)?;
            Ok(Render {
                compact: format!("{}\tresolved\t{}", gate.id, gate.answer),
                json: Json::gate(&Gate::Resolved(gate)),
            })
        }
        Action::FrontierSet { repo, forge, prs } => {
            if repo.trim().is_empty() {
                // frontierRepo runs before the store call in the script.
                return Err(OrchError::Usage("set --repo <dir> or ORCH_REPO".to_owned()));
            }
            let value = store.frontier_set(repo, Some(forge), prs.clone())?;
            Ok(Render {
                compact: frontier_line(&value),
                json: Json::frontier(&value),
            })
        }
        Action::FrontierShow => {
            let value = store.frontier_show()?;
            Ok(Render {
                compact: frontier_line(&value),
                json: Json::frontier(&value),
            })
        }
        Action::Status => {
            let report = store.status_render()?;
            Ok(Render {
                compact: status_lines(&report),
                json: Json::status(&report),
            })
        }
        Action::StandingShow => {
            let rows = store.standing_show()?;
            Ok(Render {
                compact: compact_rows(
                    &rows
                        .iter()
                        .map(|row| format!("{}. {}", row.number, row.line))
                        .collect::<Vec<_>>(),
                    Some(4),
                    "(no standing orders)",
                ),
                json: Json::Arr(rows.iter().map(Json::standing).collect()),
            })
        }
        Action::StandingAdd { line } => {
            let item = store.standing_add(line)?;
            Ok(Render {
                compact: format!("{}. {}", item.number, item.line),
                json: Json::standing(&item),
            })
        }
    }
}

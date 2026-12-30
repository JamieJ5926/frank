//! The `project` approval mode: which calls run with no question, and which leave the project folder.
//! [`project_held`] reads a call for [`super::Rules::judge`]; [`protected_refusal`] refuses a write to a
//! path the user protected, in every mode.

use super::*;

/// The tools that read (a web page included), or only touch the session, its helpers or the memory. They run no
/// command of their own, so they run with no question in `project` mode. Every other tool not named in
/// [`project_held`] or in [`ProjectRules::free_tools`] asks.
const FREE_TOOLS: &[&str] = &[
    "ask",
    "ast_block",
    "ast_grep",
    "board_add",
    "board_claim",
    "board_list",
    "board_update",
    "checkpoint",
    "compact",
    "computer_snapshot",
    "context_notes",
    "find",
    "grep",
    "history_search",
    "hub",
    "jobs",
    "kb",
    "load_tools",
    "ls",
    "memory",
    "new_context",
    "read",
    "todo",
    "wait",
    "web_search",
    "webfetch",
    "yield",
];

/// What `project` holds one call for: each reason, and whether the call leaves the project folder (an approval of
/// it then releases the box for it).
#[derive(Default)]
pub(super) struct Held {
    pub(super) reasons: Vec<String>,
    pub(super) leaves: bool,
    /// Whether a yes covers the call for the rest of the chat: set only by the `leaveProject` and network reasons.
    pub(super) grantable: bool,
}

impl Held {
    fn push(&mut self, reason: String, leaves: bool) {
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
        self.leaves |= leaves;
    }
}

/// The reasons `project` holds a call for, or `None` when it runs with no question. `chat_grants` is true only in
/// `project` mode: `always-ask` records no chat grant and consults none.
pub(super) fn project_held(
    policy: &DenyPolicy,
    rules: &ProjectRules,
    tool: &str,
    args: &Value,
    cwd: &Path,
    chat_grants: bool,
) -> Option<Held> {
    let places = Places::new(args, cwd);
    let mut held = Held::default();
    match tool {
        "write" => write_held(policy, rules, args, &places, chat_grants, &mut held),
        "edit" | "ast_rewrite" => file_held(policy, rules, tool, args, &places, &mut held),
        name if name == rules.task => task_held(rules, args, cwd, &mut held),
        "bash" => bash_held(policy, rules, args, cwd, &places, chat_grants, &mut held),
        "browser_session" => browser_held(policy, rules, args, &mut held),
        "eval" if !rules.boxed => held.push("runs a command without a safety box: eval".to_owned(), false),
        "eval" => {}
        _ if FREE_TOOLS.contains(&tool) || rules.free_tools.contains(tool) => {}
        _ => held.push(format!("approval required for {tool}"), false),
    }
    (!held.reasons.is_empty()).then_some(held)
}

/// The URL-style prefixes the `write` tool reads as a device, a process, a child or a merge conflict. The tool's own
/// names are `frank-tool-api::prefix` and `frank-tools` `write.rs`, which this crate does not depend on.
const DEVICE_PREFIX: &str = "fr://";
const PROCESS_PREFIX: &str = "proc://";
const CHILD_PREFIX: &str = "agent://";
const CONFLICT_PREFIX: &str = "conflict://";

/// The file suffixes the `write` tool reads a database or an archive by (`write.rs` `sqlite_target`, `archive.rs`
/// `SUFFIXES`).
const DATABASE_SUFFIXES: &[&str] = &[".db", ".sqlite", ".sqlite3"];
const ARCHIVE_SUFFIXES: &[&str] = &[".tar.gz", ".tgz", ".tar", ".zip"];

/// The environment the tools read: a write, edit or helper path takes `HOME` from the process, not from the call.
fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The place a `write`, `edit`, `ast_rewrite` or `task` path names, resolved as the tools resolve it, or `None` when
/// this gate cannot place it. The tools read a leading `@`, a unicode space and a `scheme://` URL (`file://` included)
/// by rules this crate does not carry, so such a name is not placed and asks. Any other `:` is part of the name.
fn place_of(name: &str, cwd: &Path) -> Option<PathBuf> {
    if name.starts_with('@') || name.contains("://") || name.chars().any(|c| c != ' ' && c.is_whitespace()) {
        return None;
    }
    resolve_target(name, Some(cwd), &process_env).and_then(|joined| physical(&joined))
}

/// The file a `write` path writes, as `write.rs` reads the path: an `archive.zip:member` path writes the archive, named
/// by the last `:` whose left side ends with an archive suffix (`archive::target_of`), and a `database.db:table` path
/// writes the database before its first `:`. Any other path is the file itself.
fn write_file_of(path: &str) -> &str {
    for (index, _) in path.rmatch_indices(':') {
        let archive = &path[..index];
        if ARCHIVE_SUFFIXES.iter().any(|suffix| archive.ends_with(suffix)) {
            return archive;
        }
    }
    match path.split_once(':') {
        Some((database, _)) if DATABASE_SUFFIXES.iter().any(|suffix| database.ends_with(suffix)) => database,
        _ => path,
    }
}

/// The reasons a `write`, `edit` or `ast_rewrite` call is held for: a name the gate cannot place, and a target outside
/// the project folder.
fn file_held(
    policy: &DenyPolicy,
    rules: &ProjectRules,
    tool: &str,
    args: &Value,
    places: &Places<'_>,
    held: &mut Held,
) {
    for name in write_names(tool, args) {
        if place_of(&name, places.cwd).is_none() {
            held.push(format!("cannot place the path the tool writes: {name}"), true);
        }
    }
    for target in path_targets(policy, tool, args, places) {
        if !inside(&target.path, &rules.roots) && !inside(&target.path, &rules.seat_roots) {
            held.push(format!("writes outside the project folder: {}", target.path.display()), true);
        }
    }
}

/// The reasons a `write` call is held for. A `fr://<name>` path runs that device, so it is judged as its tool with the
/// `content` as its arguments. A `proc://` path sends input to, stops or changes one of the session's own jobs and
/// services, and runs with no question. A `conflict://` path resolves a merge conflict the session's `read` registered:
/// it runs with no question only when the box is on, since the box's `check_write` refuses a file outside the project;
/// with the box off the gate cannot see the file, so it asks. An `agent://` path messages a child, which judges its own
/// calls. Any other path is a file.
fn write_held(
    policy: &DenyPolicy,
    rules: &ProjectRules,
    args: &Value,
    places: &Places<'_>,
    chat_grants: bool,
    held: &mut Held,
) {
    let path = args.get("path").and_then(Value::as_str).unwrap_or_default();
    if let Some(name) = path.strip_prefix(DEVICE_PREFIX) {
        device_held(policy, rules, name, args, places.cwd, chat_grants, held);
    } else if path.starts_with(CONFLICT_PREFIX) {
        if !rules.boxed {
            held.push("resolves a merge conflict with the OS box off: the gate cannot see the file".to_owned(), true);
        }
    } else if !(path.starts_with(PROCESS_PREFIX) || path.starts_with(CHILD_PREFIX)) {
        file_held(policy, rules, "write", args, places, held);
    }
}

/// Whether a device write's `content` asks for the device's docs rather than a run: empty, `?` or `help`, as the write
/// tool reads it (`device::DeviceTool::wants_docs`).
fn wants_docs(content: &str) -> bool {
    matches!(content.trim().to_ascii_lowercase().as_str(), "" | "?" | "help")
}

/// The reasons a `fr://<name>` write is held for: those of the device's own tool, judged with the write's `content` as
/// its arguments. A docs request runs with no question. Other content that is not a JSON object asks, since the device
/// would refuse or run it unread.
fn device_held(
    policy: &DenyPolicy,
    rules: &ProjectRules,
    name: &str,
    args: &Value,
    cwd: &Path,
    chat_grants: bool,
    held: &mut Held,
) {
    let name = name.trim().trim_matches('/');
    let content = args.get("content").and_then(Value::as_str).unwrap_or_default();
    if wants_docs(content) {
        return;
    }
    let Some(inner) = serde_json::from_str::<Value>(content).ok().filter(Value::is_object) else {
        held.push(format!("approval required for {DEVICE_PREFIX}{name}: its arguments are not a JSON object"), false);
        return;
    };
    if let Some(inner_held) = project_held(policy, rules, name, &inner, cwd, chat_grants) {
        for reason in inner_held.reasons {
            held.push(reason, false);
        }
        held.leaves |= inner_held.leaves;
        held.grantable |= inner_held.grantable;
    }
}

/// The reasons a `task` call is held for. Each item's helper runs in the directory `cwd_of` picks: its `cwd`; else its
/// absolute `repo` when that is another git repository from the chat's, shared or not;
/// else the chat's own folder, which runs with no question. An item asks when it names a `machine`, or the directory it
/// runs in is on another machine, lies outside the project folder, or this gate cannot place. A call with no `tasks` (a
/// `wait` or an `amend`) starts nothing and runs with no question.
fn task_held(rules: &ProjectRules, args: &Value, cwd: &Path, held: &mut Held) {
    let Some(items) = args.get("tasks").and_then(Value::as_array) else {
        return;
    };
    for item in items {
        if let Some(machine) = item.get("machine").and_then(Value::as_str) {
            held.push(format!("starts a helper on another machine: {machine}"), true);
        }
        let text = |key: &str| {
            item.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        };
        if let Some(dir) = text("cwd") {
            judge_helper_dir("cwd", dir, rules, cwd, held);
        } else if let Some(repo) = text("repo").filter(|repo| Path::new(repo).is_absolute())
            && !(rules.same_repository)(Path::new(repo), cwd)
        {
            judge_helper_dir("repo", repo, rules, cwd, held);
        }
    }
}

/// Judges the directory a helper runs in, `dir` as the item names it under `key`: one on another machine, one this
/// gate cannot place, and one outside the project folder all ask.
fn judge_helper_dir(key: &str, dir: &str, rules: &ProjectRules, cwd: &Path, held: &mut Held) {
    if remote_dir(dir) {
        held.push(format!("starts a helper on another machine: {dir}"), true);
        return;
    }
    match place_of(dir, cwd) {
        Some(place) if inside(&place, &rules.roots) => {}
        Some(place) => held.push(
            format!("starts a helper outside the project folder: {}", place.display()),
            true,
        ),
        None => held.push(format!("cannot place the helper's {key}: {dir}"), true),
    }
}

/// The `browser_session` actions that only look: they open, read, screenshot or close a page and send nothing the page
/// did not already get. Any other action, and any action this list does not name, asks in `project` mode.
const LOOKING_BROWSER_ACTIONS: &[&str] = &[
    "tabs",
    "open",
    "navigate",
    "goto",
    "observe",
    "extract",
    "screenshot",
    "close",
];

/// The `browser_session` actions that act on the page and can send. On a loopback page they are not held; any other
/// action this list and `LOOKING_BROWSER_ACTIONS` do not name is held even there.
const ACTING_BROWSER_ACTIONS: &[&str] = &["click", "type", "fill", "press", "evaluate"];

/// The reasons a `browser_session` call is held for: its action is not one that only looks, and it is not an acting
/// action on a loopback page, or it opens an address that is not `http` or `https` (a `javascript:` or `data:` URL). A
/// call carries one action, so that one action decides it.
fn browser_held(policy: &DenyPolicy, rules: &ProjectRules, args: &Value, held: &mut Held) {
    let action = args.get("action").and_then(Value::as_str).unwrap_or_default();
    if !LOOKING_BROWSER_ACTIONS.contains(&action)
        && !(ACTING_BROWSER_ACTIONS.contains(&action)
            && (rules.page_url)(args).is_some_and(|url| loopback_url(&url, &policy.loopback_hosts)))
    {
        held.push(format!("approval required for browser_session {action}"), false);
    }
    let opens = matches!(action, "navigate" | "goto" | "open");
    if opens
        && args
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|url| !url.starts_with("http://") && !url.starts_with("https://"))
    {
        held.push(format!("opens an address that is not a web page: {action}"), false);
    }
}

/// The refusal for a write, or a delete or move, that reaches a place the user's `protectedPaths` name. It applies
/// in every approval mode. `None` when no such place is reached.
pub(super) fn protected_refusal(
    policy: &DenyPolicy,
    tool: &str,
    args: &Value,
    places: &Places<'_>,
) -> Option<String> {
    if policy.user_protected_entries.is_empty() {
        return None;
    }
    call_targets(policy, tool, args, places)
        .iter()
        .find_map(|target| policy.protected_hit(target))
}

/// The places a call writes, removes or moves, for every tool that writes by its arguments: `bash` by its command,
/// `write`, `edit` and `ast_rewrite` by their paths.
fn call_targets(policy: &DenyPolicy, tool: &str, args: &Value, places: &Places<'_>) -> Vec<Target> {
    match tool {
        "write" | "edit" | "ast_rewrite" => path_targets(policy, tool, args, places),
        "bash" => {
            let Some(text) = command_text(tool, args) else {
                return Vec::new();
            };
            let lookup = call_lookup(args);
            let reading = Reading::new(tool, text, &lookup, &policy.wrappers);
            let Some(parsed) = &reading.parsed else {
                return Vec::new();
            };
            let known = |name: &str| command_value(name, &parsed.touched, &lookup);
            let shell_opts = shell_options_set(parsed, &lookup);
            bash_walk(policy, parsed, places, &known, shell_opts, None).0
        }
        _ => Vec::new(),
    }
}

/// The reasons a `bash` call is held for: the box, `leaveProject`, a remote `cwd`, a command that cannot be read,
/// a publish or network command, a write outside the roots, and a mass delete. A command the chat's yes covers (see
/// [`granted_command`]) is not held for `leaveProject` or for its network use, and it always leaves the project, so its
/// yes runs with the leave it was granted. Under `always-ask` (`chat_grants` false) no grant applies.
fn bash_held(
    policy: &DenyPolicy,
    rules: &ProjectRules,
    args: &Value,
    cwd: &Path,
    places: &Places<'_>,
    chat_grants: bool,
    held: &mut Held,
) {
    let granted = chat_grants && granted_command(rules, args, cwd);
    if granted {
        held.leaves = true;
    }
    if args.get("leaveProject").and_then(Value::as_bool) == Some(true) && !granted {
        held.push("asks to run outside the project's box".to_owned(), true);
        held.grantable = true;
    }
    if !rules.boxed {
        held.push("runs a command without a safety box: bash".to_owned(), false);
    }
    if let Some(dir) = args.get("cwd").and_then(Value::as_str)
        && remote_dir(dir)
    {
        held.push(format!("runs on another machine: {dir}"), true);
    }
    let Some(text) = command_text("bash", args) else {
        return;
    };
    let lookup = call_lookup(args);
    let reading = Reading::new("bash", text, &lookup, &policy.wrappers);
    let Some(parsed) = &reading.parsed else {
        held.push("cannot read the command".to_owned(), false);
        return;
    };
    for pattern in policy
        .publishes
        .iter()
        .filter(|pattern| lists(pattern, parsed, &reading, &policy.wrappers))
    {
        held.push(format!("publishes or sends: {}", pattern.source), true);
    }
    if parsed.all().into_iter().any(is_rsync_host) {
        held.push("publishes or sends: rsync".to_owned(), true);
    }
    for pattern in policy
        .uses_network
        .iter()
        .filter(|pattern| lists(pattern, parsed, &reading, &policy.wrappers))
    {
        if granted
            || (rules.boxed && loopback_only(pattern, parsed, &policy.wrappers, &policy.loopback_hosts))
        {
            continue;
        }
        held.push(format!("uses the network: {}", pattern.source), true);
        held.grantable = true;
    }
    let shell_opts = shell_options_set(parsed, &lookup);
    let known = |name: &str| command_value(name, &parsed.touched, &lookup);
    let (targets, deletes) =
        bash_walk(policy, parsed, places, &known, shell_opts, Some(rules.many_deletes));
    for target in targets {
        if !inside(&target.path, &rules.roots) {
            held.push(
                format!("writes outside the project folder: {}", target.path.display()),
                true,
            );
        }
    }
    if deletes {
        held.push("deletes many files".to_owned(), false);
    }
}

/// Whether a list entry (`publishes` or `usesNetwork`) names a command the call runs. A literal reads the
/// leading words of each simple command; a command that hands its text to a shell is matched as text.
fn lists(pattern: &Pattern, parsed: &Parsed, reading: &Reading, wrappers: &[String]) -> bool {
    match &pattern.words {
        Some(literal) if !parsed.runs_text => parsed
            .all()
            .into_iter()
            .any(|simple| literal_matches(literal, &leading_words(&simple.words), wrappers)),
        _ => pattern.is_match(&reading.text),
    }
}

/// The words a command runs as, with the global options `git` takes before its subcommand (`git -C dir`) and
/// the `-m` of `python -m pip` removed, so a list entry reads them as written.
fn leading_words(words: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(words.len());
    let mut at = 0;
    while let Some(word) = words.get(at) {
        out.push(word.clone());
        at += 1;
        if basename(word) == "git" {
            while let Some(option) = words.get(at).filter(|w| w.starts_with('-')) {
                at += if matches!(
                    option.as_str(),
                    "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" | "--config-env"
                ) {
                    2
                } else {
                    1
                };
            }
        } else if is_python_word(word)
            && words.get(at).is_some_and(|w| w == "-m")
            && let Some(module) = words.get(at + 1)
        {
            out.pop();
            out.push(module.clone());
            at += 2;
        }
    }
    out
}

/// The flags of one fetch program, `curl` or `wget`, that the loopback exemption reads. A letter or name missing here
/// only makes the call ask, so the lists stay to what each program surely does with them.
struct FetchFlags {
    /// Short-option letters that set a proxy, a config file, a resolver, a crawl or a URL list: any one asks.
    forbidden_short: &'static str,
    /// Short-option letters that take a value: the next word is the value, or the rest of the cluster is.
    value_short: &'static str,
    /// Long options that do the same as `forbidden_short`, by name or by a prefix of the name.
    forbidden_long: &'static [&'static str],
    /// Long options that take a value as the next word, unless the value follows `=`.
    value_long: &'static [&'static str],
}

const CURL_FLAGS: FetchFlags = FetchFlags {
    forbidden_short: "xKU:",
    value_short: "AbCcDdEeFHmoPQrtTuwXYyz",
    forbidden_long: &[
        "--proxy",
        "--noproxy",
        "--preproxy",
        "--socks",
        "--connect-to",
        "--resolve",
        "--config",
        "--next",
        "--unix-socket",
        "--abstract-unix-socket",
        "--url",
        "--doh",
        "--dns",
        "--alt-svc",
        "--request-target",
    ],
    value_long: &[
        "--user-agent",
        "--cookie",
        "--cookie-jar",
        "--continue-at",
        "--dump-header",
        "--data",
        "--data-ascii",
        "--data-binary",
        "--data-raw",
        "--data-urlencode",
        "--referer",
        "--cert",
        "--form",
        "--form-string",
        "--header",
        "--max-time",
        "--output",
        "--ftp-port",
        "--quote",
        "--range",
        "--upload-file",
        "--user",
        "--write-out",
        "--request",
        "--speed-limit",
        "--speed-time",
        "--time-cond",
        "--json",
        "--retry",
        "--retry-delay",
        "--retry-max-time",
        "--connect-timeout",
        "--limit-rate",
        "--max-filesize",
    ],
};

const WGET_FLAGS: FetchFlags = FetchFlags {
    forbidden_short: "eirpmHDB",
    value_short: "aAIlOoPQRtTUwX",
    forbidden_long: &[
        "--proxy",
        "--no-proxy",
        "--use-proxy",
        "--execute",
        "--input-file",
        "--recursive",
        "--page-requisites",
        "--mirror",
        "--span-hosts",
        "--domains",
        "--base",
    ],
    value_long: &[
        "--output-file",
        "--output-document",
        "--directory-prefix",
        "--tries",
        "--timeout",
        "--wait",
        "--user-agent",
        "--accept",
        "--reject",
        "--level",
        "--quota",
        "--include-directories",
        "--exclude-directories",
        "--header",
        "--post-data",
        "--post-file",
        "--body-data",
        "--body-file",
        "--user",
        "--password",
        "--referer",
        "--limit-rate",
        "--read-timeout",
        "--connect-timeout",
        "--append-output",
    ],
};

/// Whether a `usesNetwork` hit for `pattern` is a `curl` or `wget` that stays on this machine. Every simple command
/// that runs it must be a [`loopback_fetch`], and a command that hands text to a shell is never one. The caller
/// checks that the call is boxed.
fn loopback_only(pattern: &Pattern, parsed: &Parsed, wrappers: &[String], hosts: &[String]) -> bool {
    let Some(literal) = pattern.words.as_deref() else {
        return false;
    };
    let [name] = literal else {
        return false;
    };
    let flags = match name.as_str() {
        "curl" => &CURL_FLAGS,
        "wget" => &WGET_FLAGS,
        _ => return false,
    };
    if parsed.runs_text {
        return false;
    }
    let mut fetches = false;
    for simple in parsed.all() {
        if literal_matches(literal, &leading_words(&simple.words), wrappers) {
            if !loopback_fetch(simple, name, flags, hosts) {
                return false;
            }
            fetches = true;
        }
    }
    fetches
}

/// Whether one simple command runs `name` as itself and names at least one loopback URL, with no flag from `flags`
/// that sets a proxy, resolver, config, socket, second URL or crawl. A word with an expansion, or one the reader cannot
/// spell, asks. Assignments before the program (such as `http_proxy=`) ask too.
fn loopback_fetch(simple: &Simple, name: &str, flags: &FetchFlags, hosts: &[String]) -> bool {
    if simple.assigned || !simple.subs.is_empty() || simple.expansions.iter().any(|e| *e != Expansion::Literal) {
        return false;
    }
    let Some(program) = program_index(&simple.words) else {
        return false;
    };
    if simple.words[program] != name {
        return false;
    }
    let mut urls = 0;
    let mut value_next = false;
    for word in &simple.words[program + 1..] {
        if unknown(word) {
            return false;
        }
        if std::mem::take(&mut value_next) {
            continue;
        }
        if word == "--" {
            return false;
        }
        if word.starts_with("--") {
            let option = word.split_once('=').map_or(word.as_str(), |(option, _)| option);
            if flags
                .forbidden_long
                .iter()
                .any(|full| is_long_option(option, full) || option.starts_with(*full))
            {
                return false;
            }
            value_next = !word.contains('=') && flags.value_long.contains(&option);
        } else if let Some(letters) = word.strip_prefix('-').filter(|letters| !letters.is_empty()) {
            for (i, letter) in letters.char_indices() {
                if flags.forbidden_short.contains(letter) {
                    return false;
                }
                if flags.value_short.contains(letter) {
                    value_next = i + letter.len_utf8() == letters.len();
                    break;
                }
            }
        } else if loopback_url(word, hosts) {
            urls += 1;
        } else {
            return false;
        }
    }
    urls > 0 && !value_next
}

/// Whether `word` is an `http` or `https` URL whose host is one of `hosts` (the deny defaults' `loopbackHosts`, any case)
/// or an IP address that is loopback, with an optional port. A user part (`user@host`) or any other host reads as not
/// loopback.
fn loopback_url(word: &str, hosts: &[String]) -> bool {
    let Some(rest) = word
        .strip_prefix("http://")
        .or_else(|| word.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (host, port) = match authority.strip_prefix("[::1]") {
        Some(port) => ("[::1]", port),
        None => {
            let at = authority.find(':').unwrap_or(authority.len());
            (&authority[..at], &authority[at..])
        }
    };
    let port_ok = port.is_empty()
        || port
            .strip_prefix(':')
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    let host = host.strip_prefix('[').and_then(|inner| inner.strip_suffix(']')).unwrap_or(host);
    let loopback = hosts.iter().any(|known| known.eq_ignore_ascii_case(host))
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    loopback && port_ok
}

/// Whether a simple command is `rsync` with an operand that names a host (`host:path`), a copy that sends.
fn is_rsync_host(simple: &Simple) -> bool {
    program_word(&simple.words).is_some_and(|program| basename(program) == "rsync")
        && simple.words.iter().skip(1).any(|word| {
            !word.starts_with('-')
                && word.contains(':')
                && !word.starts_with('/')
                && !word.starts_with('.')
                && !unknown(word)
        })
}

/// Whether a bash `cwd` names another machine: the `ssh://` form, or `user@host:path` as the bash tool reads it.
fn remote_dir(dir: &str) -> bool {
    dir.starts_with("ssh://") || dir.split_once(':').is_some_and(|(host, _)| host.contains('@'))
}

/// Whether `path` is inside one of `roots`, both as their places on disk.
fn inside(path: &Path, roots: &[PathBuf]) -> bool {
    roots
        .iter()
        .any(|root| physical(root).is_some_and(|root| within(path, &root)))
}

/// The names a `write`, `edit` or `ast_rewrite` call may write: its `path` (the file a `write` database or archive path
/// names), the files its `patch` names, and the files its `anchor` or `input` payload names. The gate reads every one, so
/// it never judges less than the tools write.
fn write_names(tool: &str, args: &Value) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if let Some(path) = args.get("path").and_then(Value::as_str) {
        names.push((if tool == "write" { write_file_of(path) } else { path }).to_owned());
    }
    names.extend(args.get("patch").and_then(Value::as_str).map(patch_names).unwrap_or_default());
    for payload in ["anchor", "input"] {
        names.extend(args.get(payload).and_then(Value::as_str).map(anchor_names).unwrap_or_default());
    }
    names
}

/// The places a `write`, `edit` or `ast_rewrite` call writes, the names of [`write_names`] resolved as the tools resolve
/// them against the session directory. A name read from the process environment, as the tools read `HOME`.
fn path_targets(policy: &DenyPolicy, tool: &str, args: &Value, places: &Places<'_>) -> Vec<Target> {
    let mut out = Vec::new();
    for name in write_names(tool, args) {
        push_target(&name, Some(places.cwd), &process_env, Reach::Write, &policy.device_paths, &mut out);
    }
    out
}

/// The files a unified or `*** ` patch names: its `---` and `+++` headers, `rename` lines and `*** File:` lines,
/// each path as written, a tab-separated date dropped.
fn patch_names(patch: &str) -> Vec<String> {
    patch
        .lines()
        .filter_map(|line| {
            let rest = line
                .strip_prefix("+++ ")
                .or_else(|| line.strip_prefix("--- "))
                .or_else(|| line.strip_prefix("rename to "))
                .or_else(|| line.strip_prefix("rename from "))
                .or_else(|| line.strip_prefix("*** Update File: "))
                .or_else(|| line.strip_prefix("*** Add File: "))
                .or_else(|| line.strip_prefix("*** Delete File: "))
                .or_else(|| line.strip_prefix("*** Move to: "))?;
            let name = rest.split('\t').next()?.trim();
            (!name.is_empty()).then(|| name.to_owned())
        })
        .collect()
}

/// The files an anchored edit payload names: each `[PATH#TAG]` section, each `MV` destination and each sloppy `path` or
/// `file` attribute.
fn anchor_names(payload: &str) -> Vec<String> {
    payload.lines().flat_map(anchor_line_names).collect()
}

/// The names one line of an anchored payload names. A `MV` destination loses its quotes, as the edit parser reads it.
fn anchor_line_names(line: &str) -> Vec<String> {
    let line = line.trim();
    if let Some(rest) = line.strip_prefix('[') {
        return rest.split(['#', ']']).next().map(str::to_owned).into_iter().collect();
    }
    if let Some(dest) = line.strip_prefix("MV ") {
        let dest = dest.trim().trim_matches('"').trim_matches('\'');
        return (!dest.is_empty()).then(|| dest.to_owned()).into_iter().collect();
    }
    ["path", "file"]
        .iter()
        .filter_map(|name| attr_value(line, name))
        .collect()
}

/// The value of attribute `name` on `line`, read as the edit tool's sloppy parser reads it (`extract_attr`): the first
/// `name` on the line, an `=` after it (spaces allowed), then a double- or single-quoted value or a bare word.
fn attr_value(line: &str, name: &str) -> Option<String> {
    let at = line.to_ascii_lowercase().find(name)?;
    let rest = line[at + name.len()..].trim_start().split_once('=')?.1.trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        return quoted.split_once('"').map(|(value, _)| value.to_owned());
    }
    if let Some(quoted) = rest.strip_prefix('\'') {
        return quoted.split_once('\'').map(|(value, _)| value.to_owned());
    }
    rest.split_whitespace()
        .next()
        .map(|word| word.trim_end_matches('>').to_owned())
}

/// The places one bash command's simple commands write, remove or move, with links resolved: output redirections,
/// and the operands of the file programs `rm`, `rmdir`, `mv`, `tee`, `touch`, `mkdir`, `truncate`, `cp`, `ln`,
/// `install`, `rsync`, `chmod`, `chown`, `sed -i` and `dd of=`.
fn simple_targets(
    simple: &Simple,
    here: Option<&Dir>,
    lookup: &dyn Fn(&str) -> Option<String>,
    devices: &[String],
    out: &mut Vec<Target>,
) {
    let dir = here.map(|d| d.physical.as_path());
    for raw in simple.writes.iter().flatten() {
        push_target(raw, dir, lookup, Reach::Write, devices, out);
    }
    let words = simple.words.as_slice();
    let Some(at) = program_index(words) else {
        return;
    };
    let args = &words[at + 1..];
    let operands: Vec<&str> = args
        .iter()
        .filter(|w| !w.starts_with('-') && !matches!(w.as_str(), ";" | "+"))
        .map(String::as_str)
        .collect();
    let (picked, reach): (Vec<&str>, Reach) = match basename(&words[at]) {
        "rm" | "rmdir" | "mv" => (operands, Reach::Remove),
        "tee" | "touch" | "mkdir" | "truncate" => (operands, Reach::Write),
        "cp" | "ln" | "install" | "rsync" => (operands.last().copied().into_iter().collect(), Reach::Write),
        "chmod" | "chown" => (operands.get(1..).unwrap_or_default().to_vec(), Reach::Write),
        "sed" if in_place(args) => {
            let scripted = args.iter().any(|w| {
                w.starts_with("-e") || w.starts_with("-f") || w == "--expression" || w == "--file"
            });
            let files = if scripted {
                operands
            } else {
                operands.get(1..).unwrap_or_default().to_vec()
            };
            (files, Reach::Write)
        }
        "dd" => (args.iter().filter_map(|w| w.strip_prefix("of=")).collect(), Reach::Write),
        _ => return,
    };
    for raw in picked {
        push_target(raw, dir, lookup, reach, devices, out);
    }
}

/// Whether a `sed` argument list edits in place (`-i`, `-Ei`, `--in-place`).
fn in_place(args: &[String]) -> bool {
    args.iter().any(|w| {
        w.starts_with("--in-place") || (w.starts_with('-') && !w.starts_with("--") && w.contains('i'))
    })
}

/// Adds one place a command writes, resolved against `dir` and followed through links. A path that starts with one
/// of `devices` (the deny defaults' `devicePaths`) is not a file. A name the command cannot spell is skipped.
fn push_target(
    raw: &str,
    dir: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<String>,
    reach: Reach,
    devices: &[String],
    out: &mut Vec<Target>,
) {
    if unknown(raw) {
        return;
    }
    let Some(joined) = resolve_target(raw, dir, lookup) else {
        return;
    };
    let joined_text = joined.to_string_lossy();
    if devices
        .iter()
        .any(|device| joined_text.starts_with(device.as_str()))
    {
        return;
    }
    let path = match reach {
        Reach::Remove => physical_target(raw, &joined),
        Reach::Write => physical(&joined),
    };
    if let Some(path) = path {
        out.push(Target { path, reach });
    }
}

/// Every place a bash command writes, removes or moves, and whether one of its simple commands deletes more files
/// than `many` (`None` skips the count). The walk tracks the directory each command runs in, as the delete scan does.
fn bash_walk(
    policy: &DenyPolicy,
    parsed: &Parsed,
    places: &Places<'_>,
    lookup: &dyn Fn(&str) -> Option<String>,
    shell_opts: bool,
    many: Option<usize>,
) -> (Vec<Target>, bool) {
    let walk = Walk {
        lookup,
        shell_opts,
        movers: &parsed.movers,
    };
    let mut targets = Vec::new();
    let mut deletes = false;
    walk.run(&parsed.simples, places.start().cloned(), &mut |simple, here| {
        simple_targets(simple, here, lookup, &policy.device_paths, &mut targets);
        if let Some(many) = many {
            deletes |= deletes_many(simple, here, lookup, &policy.wrappers, many);
        }
    });
    (targets, deletes)
}

/// Walks simple commands in order, substitutions first, with the directory each one runs in. `step_dir` moves
/// the directory past each command as the delete scan does.
struct Walk<'a> {
    lookup: &'a dyn Fn(&str) -> Option<String>,
    shell_opts: bool,
    movers: &'a BTreeSet<String>,
}

impl Walk<'_> {
    fn run(
        &self,
        simples: &[Simple],
        mut here: Option<Dir>,
        visit: &mut dyn FnMut(&Simple, Option<&Dir>),
    ) {
        let mut moved = false;
        let mut prev_end = End::Seq;
        for simple in simples {
            for sub in &simple.subs {
                self.run(sub, here.clone(), visit);
            }
            let chained = matches!(prev_end, End::Seq | End::And);
            prev_end = simple.end;
            visit(simple, here.as_ref());
            if simple.expansions[0] != Expansion::Literal {
                here = None;
                moved = false;
            }
            if program_word(&simple.words).is_some_and(|name| self.movers.contains(name)) {
                here = None;
                moved = false;
            }
            step_dir(
                simple,
                &mut here,
                &mut moved,
                chained,
                self.lookup,
                self.shell_opts,
            );
        }
    }
}

/// Whether one simple command deletes more than `many` files, or a delete whose files the gate cannot name: a
/// glob or brace target, an unreadable word, a recursive delete of a folder with more entries, `find -delete`,
/// `find -exec rm`, `xargs rm`, `git clean -f`, or a program the gate cannot name.
fn deletes_many(
    simple: &Simple,
    here: Option<&Dir>,
    lookup: &dyn Fn(&str) -> Option<String>,
    wrappers: &[String],
    many: usize,
) -> bool {
    let words = simple.words.as_slice();
    let Some(program) = program_index(words) else {
        return false;
    };
    if unknown(&words[program]) {
        return true;
    }
    if words.iter().any(|w| basename(w) == "find")
        && (words.iter().any(|w| w == "-delete")
            || words.windows(2).any(|pair| {
                matches!(pair[0].as_str(), "-exec" | "-execdir" | "-ok" | "-okdir")
                    && basename(&pair[1]) == "rm"
            }))
    {
        return true;
    }
    if let Some(xargs) = words.iter().position(|w| basename(w) == "xargs")
        && words[xargs + 1..].iter().any(|w| basename(w) == "rm")
    {
        return true;
    }
    if basename(&words[program]) == "git" {
        let leading = leading_words(words);
        if leading.get(1).is_some_and(|w| w == "clean")
            && leading[2..]
                .iter()
                .any(|w| w == "--force" || short_flags(w).is_some_and(|f| f.contains('f')))
        {
            return true;
        }
    }
    let at = if basename(&words[program]) == "rm" {
        program
    } else if wrappers.iter().any(|w| w == basename(&words[program])) {
        match words.iter().skip(program + 1).position(|w| basename(w) == "rm") {
            Some(found) => program + 1 + found,
            None => return false,
        }
    } else {
        return false;
    };
    let mut recursive = false;
    let mut flags_done = false;
    let mut targets: Vec<&str> = Vec::new();
    for (word, expansion) in words[at + 1..].iter().zip(&simple.expansions[at + 1..]) {
        if unknown(word) || *expansion != Expansion::Literal {
            return true;
        }
        if !flags_done && word == "--" {
            flags_done = true;
        } else if !flags_done && word.starts_with('-') && word.len() > 1 {
            recursive |= if word.starts_with("--") {
                is_long_option(word, "--recursive")
            } else {
                word[1..].contains(['r', 'R'])
            };
        } else {
            targets.push(word.as_str());
        }
    }
    if !recursive {
        return targets.len() > many;
    }
    let dir = here.map(|d| d.physical.as_path());
    let mut total = 0usize;
    for target in targets {
        let Some(joined) = resolve_target(target, dir, lookup) else {
            return true;
        };
        let Some(path) = physical_target(target, &joined) else {
            return true;
        };
        total += match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => 1 + entries_up_to(&path, many),
            Ok(_) => 1,
            Err(_) => 0,
        };
        if total > many {
            return true;
        }
    }
    false
}

/// How many entries lie under `root`, stopping once the count passes `limit`. Links are not followed.
fn entries_up_to(root: &Path, limit: usize) -> usize {
    let mut count = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            count += 1;
            if count > limit {
                return count;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                stack.push(entry.path());
            }
        }
    }
    count
}

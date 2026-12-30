#[path = "policy/python_producer.rs"]
mod python_producer;
use python_producer::{python_producer_candidates, python_producer_uncertain};
use super::*;

/// The command-wide facts a python match reads beside its simples: the shell options that are set, and the
/// links the command makes (see [`link_pairs`]).
struct PythonScan<'a> {
    shell_opts: bool,
    links: &'a [(String, String)],
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct DenyFile {
    deny: Vec<String>,
    deny_regex: Vec<String>,
    ask: Vec<String>,
    ask_regex: Vec<String>,
    publishes: Vec<String>,
    uses_network: Vec<String>,
    loopback_hosts: Vec<String>,
    wrappers: Vec<String>,
    device_paths: Vec<String>,
    delete_roots: Vec<String>,
    protected_paths: Vec<String>,
    delete_regex: Vec<String>,
}

/// One `safety.bashRefuse` rule: the pattern, the replacement its refusal names, and its scope. A
/// `when TOOL:` rule applies only to a session that offers `TOOL`; a `when TOOL (foreground):` rule
/// also skips a bash call that runs in the background (`async: true`).
#[derive(Debug, Clone)]
pub(super) struct Refuse {
    pattern: Pattern,
    replacement: String,
    /// Whether the replacement names the edit or write tool as the alternative (a redirect, tee, heredoc,
    /// python-that-writes, sed -i, perl -i rule).
    names_write_tool: bool,
    kind: RefuseKind,
    tool: Option<String>,
    foreground_only: bool,
}

/// What a refuse rule is about. A redirect or tee rule may let a temp-folder write through, see
/// [`super::temp_output::allowed`]. `shipped` is set for the built-in redirect rule only: a rule of one's own
/// gets the temp exception and no more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefuseKind {
    Redirect { shipped: bool },
    Tee,
    Other,
}

/// The `[when TOOL[ (foreground)]: ]REGEX => REPLACEMENT` entries of `safety.bashRefuse`, split on the
/// first ` => `. An entry `shipped` answers for is not syntax-checked.
fn compile_refuse(entries: &[String], shipped: fn(&str) -> bool) -> Result<Vec<Refuse>, String> {
    const ORIGIN: &str = "safety.bashRefuse";
    entries
        .iter()
        .map(|entry| {
            let (scope, rule) = match entry
                .strip_prefix("when ")
                .and_then(|rest| rest.split_once(": "))
            {
                Some((scope, rule)) if !scope.is_empty() => (Some(scope), rule),
                _ => (None, entry.as_str()),
            };
            let (tool, foreground_only) = match scope.and_then(|s| s.strip_suffix(" (foreground)")) {
                Some(tool) => (Some(tool), true),
                None => (scope, false),
            };
            if tool.is_some_and(|tool| tool.contains(' ')) {
                return Err(format!(
                    "compiling {ORIGIN}: entry {entry:?} names a scope with a space: use `when TOOL:` or `when TOOL (foreground):`"
                ));
            }
            let Some((regex, replacement)) = rule.split_once(" => ") else {
                return Err(format!(
                    "compiling {ORIGIN}: entry {entry:?} has no \" => \" separator"
                ));
            };
            // Parsing the built-in rules on every turn raised peak RSS by about 1.5 MiB, and a rule
            // that cannot compile refuses every command (`Pattern::is_match`).
            let built_in = shipped(entry);
            if !built_in {
                check_syntax(regex, regex, ORIGIN)?;
            }
            let pattern = Pattern {
                source: regex.to_owned(),
                text: regex.to_owned(),
                re: OnceLock::new(),
                words: None,
            };
            // The kind is read from the replacement's opening phrase, which the shipped rules in
            // `frank-settings` keep: a rule with another opening is `Other`, and is never let through.
            let kind = if replacement
                .starts_with("use the edit tool instead of a redirect that writes a file")
            {
                RefuseKind::Redirect { shipped: built_in }
            } else if replacement.starts_with("use the edit tool instead of tee") {
                RefuseKind::Tee
            } else {
                RefuseKind::Other
            };
            Ok(Refuse {
                pattern,
                replacement: replacement.to_owned(),
                names_write_tool: replacement.contains("the edit tool")
                    || replacement.contains("the write tool"),
                kind,
                tool: tool.map(str::to_owned),
                foreground_only,
            })
        })
        .collect()
}

impl DenyPolicy {
    /// The shipped defaults, then the file's four lists and its `protectedPaths` appended. A missing file is the defaults;
    /// an unreadable one errors, so a mistyped pattern never looks applied. `shipped` says whether a
    /// `refuse` entry is one of the built-in rules.
    pub fn load(
        path: Option<&Path>,
        refuse: &[String],
        shipped: fn(&str) -> bool,
    ) -> Result<Self, String> {
        let mut policy = Self::parse(BUILT_IN_DEFAULTS, "built-in deny defaults")?;
        policy.refuse = compile_refuse(refuse, shipped)?;
        if let Some(path) = path
            && let Some(text) = read_deny_file(path)?
        {
            let file = Self::parse(&text, &format!("deny file {}", path.display()))?;
            if !file.delete_roots.is_empty()
                || !file.delete_unparsed.is_empty()
                || !file.wrappers.is_empty()
                || !file.device_paths.is_empty()
                || !file.loopback_hosts.is_empty()
            {
                return Err(format!(
                    "deny file {}: deleteRoots, deleteRegex, wrappers, devicePaths and loopbackHosts belong to the \
                     built-in defaults and cannot be set here, because the file sits in the working \
                     directory a repo controls and could widen where a delete may run",
                    path.display()
                ));
            }
            policy.user_deny = file.deny;
            // Unlike a delete root, a protected path only narrows where a delete may run.
            policy.user_protected_entries = file.protected_paths.clone();
            policy.protected_paths.extend(file.protected_paths);
            policy.ask.extend(file.ask);
            policy.publishes.extend(file.publishes);
            policy.uses_network.extend(file.uses_network);
            policy.deny_file = Some(path.to_path_buf());
        }
        Ok(policy)
    }

    /// Adds the `protectedPaths` of the deny file at `path`, a linked worktree's main checkout's, to this policy.
    /// Only protected paths are added: its other lists stay its own. A missing file adds nothing; an unparsable one errors.
    pub fn with_protected_from(mut self, path: &Path) -> Result<Self, String> {
        let Some(text) = read_deny_file(path)? else {
            return Ok(self);
        };
        let file = Self::parse(&text, &format!("deny file {}", path.display()))?;
        self.user_protected_entries.extend(file.protected_paths.iter().cloned());
        self.protected_paths.extend(file.protected_paths);
        Ok(self)
    }

    /// The `protectedPaths` the user's deny file names, as the places on disk, each unfollowed and followed.
    /// Those entries block every write in every approval mode. The shipped list is not among them.
    pub fn user_protected(&self) -> Vec<PathBuf> {
        Guarded::on_disk(&self.user_protected_entries).paths
    }

    /// The refusal for a write, or for a delete or move, that reaches a user-protected place: the target is in
    /// one of them, or, for a delete or move, is a folder above one. `None` when no such place is hit.
    pub(super) fn protected_hit(&self, target: &Target) -> Option<String> {
        if self.user_protected_entries.is_empty() {
            return None;
        }
        let hit = self.user_protected().into_iter().any(|kept| {
            within(&target.path, &kept)
                || (target.reach == Reach::Remove && within(&kept, &target.path))
        });
        hit.then(|| match &self.deny_file {
            Some(file) => format!(
                "blocked: {} is in a folder the user protected (protectedPaths in {})",
                target.path.display(),
                file.display()
            ),
            None => format!(
                "blocked: {} is in a folder the user protected (protectedPaths)",
                target.path.display()
            ),
        })
    }

    /// The agent directory an `{agentDir}/<path>` root resolves under.
    pub fn with_agent_dir(mut self, dir: &Path) -> Self {
        self.agent_dir = Some(dir.to_path_buf());
        self
    }

    /// The configured lanes folder for the `{lanesDir}` root.
    pub fn with_lanes_dir(mut self, dir: &Path) -> Self {
        self.lanes_dir = Some(dir.to_path_buf());
        self
    }

    /// The lane's own folder for the `{laneFolder}` root.
    pub fn with_lane_folder(mut self, dir: &Path) -> Self {
        self.lane_folder = Some(dir.to_path_buf());
        self
    }

    /// The tools the session offers to the model. A refuse rule scoped to a tool (`when TOOL:`) applies
    /// only when its tool is in `tools`; a rule with no scope applies either way.
    pub fn offering(mut self, tools: &HashSet<String>) -> Self {
        self.offered_tools = tools.iter().cloned().collect();
        self
    }

    /// A lane with no edit and no write tool: every write a refuse rule names is refused.
    pub fn read_only_seat(mut self) -> Self {
        self.seat_writes = SeatWrites::None;
        self
    }

    fn parse(text: &str, origin: &str) -> Result<Self, String> {
        let file: DenyFile =
            toml::from_str(text).map_err(|error| format!("parsing {origin}: {error}"))?;
        if let Some(entry) = file.protected_paths.iter().find(|entry| {
            entry.as_str() != "~" && !entry.starts_with("~/") && !Path::new(entry).is_absolute()
        }) {
            return Err(format!(
                "compiling {origin}: protected path {entry:?} is not ~, ~/<path> or an absolute path"
            ));
        }
        Ok(Self {
            deny: compile(&file.deny, &file.deny_regex, origin)?,
            user_deny: Vec::new(),
            ask: compile(&file.ask, &file.ask_regex, origin)?,
            publishes: compile(&file.publishes, &[], origin)?,
            uses_network: compile(&file.uses_network, &[], origin)?,
            loopback_hosts: file.loopback_hosts,
            user_protected_entries: Vec::new(),
            deny_file: None,
            wrappers: file.wrappers,
            device_paths: file.device_paths,
            delete_roots: file
                .delete_roots
                .iter()
                .map(|source| DeleteRoot::parse(source, origin))
                .collect::<Result<_, _>>()?,
            protected_paths: file.protected_paths,
            delete_unparsed: compile(&[], &file.delete_regex, origin)?,
            agent_dir: None,
            lane_folder: None,
            lanes_dir: None,
            refuse: Vec::new(),
            offered_tools: BTreeSet::new(),
            seat_writes: SeatWrites::Any,
        })
    }

    /// `Some("blocked by deny policy: mkfs")`: the first deny rule the call breaks, either a
    /// pattern its command matches or a recursive force delete outside every root. `cwd` is the
    /// session directory: the roots resolve against it, and a bash call's `cwd` argument and its
    /// `cd`s move where a delete target resolves.
    pub fn deny_hit(&self, tool_name: &str, args: &Value, cwd: &Path) -> Option<String> {
        self.deny_hit_at(tool_name, args, &Places::new(args, cwd))
    }

    /// [`DenyPolicy::deny_hit`] over the places the whole call resolves against.
    pub(super) fn deny_hit_at(
        &self,
        tool_name: &str,
        args: &Value,
        places: &Places<'_>,
    ) -> Option<String> {
        let text = command_text(tool_name, args)?;
        let lookup = call_lookup(args);
        let reading = Reading::new(tool_name, text, &lookup, &self.wrappers);
        // The built-in deny and power patterns are bash rules, so a write or edit path is not matched against
        // them. The user's deny patterns apply to every tool.
        if tool_name == "bash"
            && let Some(source) = deny_match(&self.deny, &reading, &self.wrappers)
        {
            return Some(format!("blocked by deny policy: {source}"));
        }
        if let Some(source) = deny_match(&self.user_deny, &reading, &self.wrappers) {
            return Some(format!("blocked by deny policy: {source}"));
        }
        if tool_name != "bash" {
            return None;
        }
        // The refuse rules are about shell syntax, so a call of a proven shape is read with its quoted text set aside.
        let syntax = syntax_text(text, &reading);
        let seen = syntax.as_deref().unwrap_or(&reading.text);
        let wrapped = wrapped_texts(seen, &self.wrappers);
        let background = args.get("async").and_then(Value::as_bool) == Some(true);
        let refused: Vec<&Refuse> = self
            .refuse
            .iter()
            .filter(|rule| {
                rule.tool
                    .as_ref()
                    .is_none_or(|tool| self.offered_tools.contains(tool))
            })
            .filter(|rule| !(rule.foreground_only && background))
            .filter(|rule| {
                let pattern = &rule.pattern;
                let matched = pattern.is_match(seen)
                    || wrapped.iter().any(|rest| pattern.is_match(rest))
                    || Self::python_payload_match(
                        pattern,
                        &reading,
                        &self.wrappers,
                        places.start(),
                        &lookup,
                    )
                    .0;
                // The shipped redirect rule is answered by the parsed redirects when the command's quoted
                // text cannot be run, so a `>` in a comparison or a here-document body is not a write. The
                // pattern still triggers the rule, so a form it never matched stays allowed as on base.
                if matched
                    && rule.kind == (RefuseKind::Redirect { shipped: true })
                    && super::quoted_redirect::parsed_decides(text, &reading, &self.wrappers)
                {
                    return super::quoted_redirect::parsed_refuses(&reading, &self.wrappers);
                }
                matched
            })
            .filter(|rule| {
                !super::temp_output::allowed(rule.kind, &reading, &self.wrappers)
            })
            .collect();
        if let Some(rule) = refused.first() {
            return Some(self.refusal(rule));
        }
        self.delete_hit(&reading, places, &lookup)
    }

    /// The refusal for the first matched rule. A no-write seat gets the no-write line only from a rule
    /// naming a write tool (`names_write_tool`, set in `compile_refuse`); every other rule names its own.
    fn refusal(&self, rule: &Refuse) -> String {
        if self.seat_writes == SeatWrites::None && rule.names_write_tool {
            return "blocked by deny policy: this seat has no write; return the findings in your report. Nothing ran: call bash again without the redirect or write step; its output is returned to you."
                .to_owned();
        }
        format!("blocked by deny policy: {} (nothing in this call ran)", rule.replacement)
    }

    /// A quoted `python -c` payload stays in `reading.text`, because `python` runs it and is not a data program.
    /// The python file-write rule is also matched against the words of each parsed `python` command, quotes removed. A heredoc or comment
    /// that only mentions python is not one of those words, so it is not refused. A piped producer's text
    /// is matched too: `producer | python3` runs the program the producer writes, see [`list_python_match`].
    fn python_payload_match(
        pattern: &Pattern,
        reading: &Reading,
        wrappers: &[String],
        here: Option<&Dir>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> (bool, bool) {
        if !pattern.source.contains("python3?") {
            return (false, false);
        }
        let Some(parsed) = &reading.parsed else {
            return (
                unparsed_producers(&reading.raw, wrappers)
                    .into_iter()
                    .any(|producer| pattern.is_match(&format!("python3 -c {producer}"))),
                false,
            );
        };
        // The names the command sets read as their unknown values, as in `delete_hit`.
        let known = |name: &str| command_value(name, &parsed.touched, lookup);
        // A link this command makes is not on disk yet when the python runs, so the disk cannot show where a
        // relative operand lands. With a link maker among the simples, the operand is judged by its trailing
        // names, as in an unknown directory.
        let here = here.filter(|_| {
            !parsed
                .all()
                .iter()
                .any(|simple| makes(simple, wrappers).is_some())
        });
        let links = link_pairs(&parsed.all(), wrappers);
        let scan = PythonScan {
            shell_opts: shell_options_set(parsed, lookup),
            links: &links,
        };
        Self::list_python_match(
            pattern,
            &parsed.simples,
            &reading.raw,
            wrappers,
            here.cloned(),
            &known,
            &scan,
        )
    }

    /// Whether a python rule matches a python simple of `simples`, or of a substitution inside one. A python
    /// simple that reads its program from stdin (see [`reads_pipe_program`]) also matches
    /// the text `python3 -c` and the words of the simple before it, when that simple ends in a pipe into it.
    /// A python behind a wrapper such as `env` is any python-named word after the wrapper, see [`python_starts`].
    /// Certainty rule: where the producer feeding a stdin-reading python cannot be resolved with certainty
    /// (an unknown token in its words, a redirect after its group close) no candidate match is guessed:
    /// [`python_ask_reason`] asks instead of allowing. The walk tracks the directory, as [`scan_deletes`].
    fn list_python_match(
        pattern: &Pattern,
        simples: &[Simple],
        raw: &str,
        wrappers: &[String],
        mut here: Option<Dir>,
        lookup: &dyn Fn(&str) -> Option<String>,
        scan: &PythonScan<'_>,
    ) -> (bool, bool) {
        let mut moved = false;
        let mut uncertain = false;
        let mut prev_end = End::Seq;
        for (at, simple) in simples.iter().enumerate() {
            let (hit, sub_uncertain) = simple.subs.iter().fold((false, false), |acc, sub| {
                let found = Self::list_python_match(pattern, sub, raw, wrappers, here.clone(), lookup, scan);
                (acc.0 || found.0, acc.1 || found.1)
            });
            uncertain |= sub_uncertain;
            if hit {
                return (true, uncertain);
            }
            let dir = here.as_ref().map(|dir| dir.physical.as_path());
            let mut hit = false;
            for start in python_starts(&simple.words, wrappers) {
                let words = simple.words[start..].join(" ");
                if pattern.is_match(&words) || (raw.contains("<<") && pattern.is_match(raw)) {
                    hit = true;
                    break;
                }
                if !reads_pipe_program(&linked_words(&simple.words[start + 1..], scan.links), dir) {
                    continue;
                }
                let candidates = python_producer_candidates(simples, at);
                if candidates.iter().any(|cand| pattern.is_match(&format!("python3 -c {cand}"))) {
                    hit = true;
                    break;
                }
                uncertain |= python_producer_uncertain(simples, at);
            }
            if hit {
                return (true, uncertain);
            }
            let chained = matches!(prev_end, End::Seq | End::And);
            prev_end = simple.end;
            if simple.expansions[0] != Expansion::Literal {
                here = None;
                moved = false;
            }
            step_dir(
                simple,
                &mut here,
                &mut moved,
                chained,
                lookup,
                scan.shell_opts,
            );
        }
        (false, uncertain)
    }

    /// `Some` when a python-write rule's producer feeding a stdin-reading python is unresolved,
    /// so the gate must ask rather than guess allow or deny; a matched candidate denies first.
    pub(super) fn python_ask_reason(
        &self,
        tool_name: &str,
        args: &Value,
        places: &Places<'_>,
    ) -> Option<String> {
        if tool_name != "bash" {
            return None;
        }
        let text = command_text(tool_name, args)?;
        let lookup = call_lookup(args);
        let reading = Reading::new(tool_name, text, &lookup, &self.wrappers);
        let rule = self.refuse.iter().find(|r| r.pattern.source.contains("python3?"))?;
        let background = args.get("async").and_then(Value::as_bool) == Some(true);
        if (rule.foreground_only && background)
            || rule.tool.as_ref().is_some_and(|t| !self.offered_tools.contains(t))
        {
            return None;
        }
        Self::python_payload_match(&rule.pattern, &reading, &self.wrappers, places.start(), &lookup)
            .1
            .then(|| "blocked by deny policy: the program piped to python3 cannot be read with certainty; ask before running it".to_owned())
    }

    /// The refusal for a recursive force delete outside every root or of a [`Guarded`] place, else `None`. Parsed first, so a
    /// quoted pattern is not a delete; an unreadable command keeps the `deleteRegex` text check.
    /// Targets resolve against the shell's directory, unknown once a `cd` may not have run.
    fn delete_hit(
        &self,
        reading: &Reading,
        places: &Places<'_>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Option<String> {
        let possible = |text: &str| {
            self.delete_unparsed
                .iter()
                .any(|pattern| pattern.is_match(text))
                .then(|| "blocked by deny policy: a possible recursive force delete (`rm -rf`) whose paths cannot be read, so they cannot be checked; run `rm` itself as a plain command in a call of its own, with no `sh`, `bash` or `eval` beside it, and literal paths inside the working directory or a temp directory".to_owned())
        };
        let unreadable = || possible(&reading.raw);
        let Some(parsed) = &reading.parsed else {
            // With no words read, a quote or an escape could spell `rm` or a flag past the pattern.
            return unreadable().or_else(|| possible(&unquoted(&reading.raw)));
        };
        let mut roots = Vec::new();
        let mut lane_roots = Vec::new();
        let mut lanes_roots = Vec::new();
        for root in &self.delete_roots {
            let Some(path) = root.resolve(places, self.agent_dir.as_deref(), self.lane_folder.as_deref(), self.lanes_dir.as_deref()) else {
                continue;
            };
            match root {
                DeleteRoot::LaneFolder => lane_roots.push(path),
                DeleteRoot::LanesDir => lanes_roots.push(path),
                _ => roots.push(path),
            }
        }
        roots.sort();
        roots.dedup();
        let out_of_order = out_of_order(parsed, &reading.text);
        let made_all = if out_of_order {
            all_makes(parsed, &self.wrappers)
        } else {
            Vec::new()
        };
        // The names the command sets read as their unknown values, so a `~`, a CDPATH or a target built
        // from them is unknown too.
        let known = |name: &str| command_value(name, &parsed.touched, lookup);
        let ctx = Scan {
            roots: &roots,
            lane_roots: &lane_roots,
            lanes_roots: &lanes_roots,
            session: places.session(),
            lookup: &known,
            unreadable: &unreadable,
            wrappers: &self.wrappers,
            out_of_order,
            made_all: &made_all,
            shell_opts: shell_options_set(parsed, lookup),
            movers: &parsed.movers,
            protected: &self.protected_paths,
            guarded: OnceCell::new(),
        };
        scan_deletes(
            &parsed.simples,
            places.start().cloned(),
            &ctx,
            &mut Vec::new(),
            blanket_reason(parsed, &reading.text, &self.wrappers),
        )
    }

    /// `Some("rm")`: the first ask pattern the call's command matches.
    pub fn ask_hit(&self, tool_name: &str, args: &Value) -> Option<String> {
        let text = command_text(tool_name, args)?;
        let lookup = call_lookup(args);
        let reading = Reading::new(tool_name, text, &lookup, &self.wrappers);
        first_match(&self.ask, &reading, &reading.text, &self.wrappers).map(str::to_owned)
    }
}

/// Programs that print, search or record what their words name and run none of it. `git` counts only
/// as `git log` without `--output`, or `git commit`. sqlite3 is not one: its dot commands and its
/// `edit()` function run programs from quoted SQL.
const QUOTED_DATA_PROGRAMS: [&str; 5] = [":", "exit", "git", "grep", "head"];

/// What the refuse rules read for a command that runs text, when the whole call has a shape proven to
/// keep its quoted text data: that text blanked. `None` otherwise, and the rules read `reading.text`.
///
/// The shape: no group, function, substitution, escape or carriage return; every simple is a [`QUOTED_DATA_PROGRAMS`]
/// program, an assignment alone, or `[timeout N] bash|sh SCRIPT`; the shell has no flag, quoted word,
/// stdin redirect, pipe into it or assignment in front, and its script is not git's own copy of a
/// commit message; and no quoted value is stored beside a shell.
fn syntax_text(text: &str, reading: &Reading) -> Option<String> {
    let parsed = reading.parsed.as_ref()?;
    if !parsed.runs_text {
        return None;
    }
    // The scanner ends a word at a carriage return, and at an expansion that is empty, where bash does
    // not: either can make it mask as a comment what bash runs.
    if text.contains('\r') || (text.contains('#') && text.contains('$')) {
        return None;
    }
    let seen = mask(text, &parsed.data);
    // `$[` and a subscript are arithmetic, which runs a substitution held in a stored value.
    if seen.contains(['(', ')', '{', '}', '`', '\\'])
        || [">|", "<&", "$[", "]=", "]+="]
            .iter()
            .any(|form| seen.contains(form))
    {
        return None;
    }
    // Quoted text is blanked in `seen`, so a separator found here is the shell's. A part holding a quote
    // or a stdin redirect must visibly be a data program's or an assignment: a shell spelled `"sh"` or
    // `$x` is none of these.
    let mut quoted_value = false;
    for part in seen
        .replace(">&", ">")
        .replace("&>", ">")
        .split(['\n', ';', '|', '&'])
    {
        if !part.contains(['"', '\'', '<']) {
            continue;
        }
        let mut words = part.split_whitespace();
        let first = words.next()?;
        let assignment = is_assignment(first);
        if !(assignment || QUOTED_DATA_PROGRAMS.contains(&first))
            || words.any(|word| matches!(word, "bash" | "sh"))
        {
            return None;
        }
        quoted_value |= assignment;
    }
    let (mut piped, mut shell) = (false, false);
    for simple in &parsed.simples {
        let input = std::mem::replace(&mut piped, simple.end == End::Pipe);
        let words: Vec<&str> = simple.words.iter().map(String::as_str).collect();
        // A name such as PATH or BASH_ENV changes what a later program is or reads.
        if !simple.sets.is_empty()
            && (words != [":"]
                || simple.sets.iter().any(|name| {
                    name.len() >= 2 && !name.contains(|c: char| c.is_ascii_lowercase())
                }))
        {
            return None;
        }
        let at = match words.as_slice() {
            ["timeout", seconds, ..] if seconds.bytes().all(|b| b.is_ascii_digit()) => 2,
            _ => 0,
        };
        match words.get(at..)? {
            ["bash" | "sh", script, ..]
                if !input
                    && !script.starts_with(['-', '+'])
                    && !unknown(script)
                    && !is_commit_message_file(script)
                    && simple.expansions[at + 1] == Expansion::Literal =>
            {
                shell = true;
            }
            ["git", "commit", ..] => {}
            // `--output` writes the formatted log, quoted text included, to a file. A word the gate
            // cannot read may be that flag.
            ["git", "log", ..]
                if words[at..]
                    .iter()
                    .zip(&simple.expansions[at..])
                    .all(|(word, expansion)| {
                        !unknown(word)
                            && *expansion == Expansion::Literal
                            && !word.starts_with("--outp")
                    }) => {}
            [program, ..] if *program != "git" && QUOTED_DATA_PROGRAMS.contains(program) => {}
            _ => return None,
        }
    }
    (!(shell && quoted_value)).then(|| collapse_whitespace(&seen))
}

/// Whether `script` may be a file `git commit` writes the message to, in any letter case.
fn is_commit_message_file(script: &str) -> bool {
    let path = script.to_ascii_lowercase();
    path.contains(".git") || path.contains("commit_editmsg")
}

/// The text without its line continuations, quote marks and escaping backslashes, as quote removal
/// leaves the words of a command.
fn unquoted(text: &str) -> String {
    text.replace("\\\n", "")
        .replace("$'", "")
        .replace("$\"", "")
        .replace(['\'', '"', '\\'], "")
}

/// Whether `word` names the long option `canonical` by a GNU-accepted prefix of it, with or
/// without an attached `=value`: `--i`, `--in`, `--in-p…` for `--in-place`; `--e`, `--ex…` for
/// `--expression`. The bare word must be a prefix of the canonical name (so `--in-placebackup`
/// and `--expressionx` do not match) and carry at most one `=`.
pub(super) fn is_long_prefix_word(word: &str, canonical: &str) -> bool {
    let stem = word.split('=').next().unwrap_or(word);
    stem.starts_with("--") && canonical.starts_with(stem) && stem.len() >= 3
}


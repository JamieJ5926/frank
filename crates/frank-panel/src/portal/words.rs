//! Plain words for the short texts the portal makes from agents' writing.

/// Characters kept of a title shown in a card or row.
pub const TITLE: usize = 140;
/// Characters kept of the job title in the agents table.
pub const ROW: usize = 60;
/// Characters kept of a longer summary, such as a post body.
pub const BODY: usize = 420;
/// Characters kept of an answer shown on a card.
pub const ANSWER: usize = 200;

/// `text` on one line as plain words: backticks dropped, lane ids and commit ids removed with their brackets
/// left empty, `branch <name>` and repository paths removed, and cut at a word boundary with `…` past `width`
/// characters. Ordinary words, numbers, dates, web addresses and money amounts stay as they are.
pub fn summary(text: &str, width: usize) -> String {
    cut(&filtered(&text.replace('`', "")), width)
}

/// `text` as `summary` makes it, but with its Markdown code spans kept whole, for a page that formats them inline.
/// The words outside the code spans are filtered as `summary` filters them; a code span is never filtered.
pub fn markdown(text: &str, width: usize) -> String {
    let mut clean = String::new();
    let mut gap = false;
    for (part, code) in code_split(text) {
        if code {
            if gap && !clean.is_empty() {
                clean.push(' ');
            }
            clean.push_str(part);
            gap = false;
            continue;
        }
        let words = filtered(part);
        let lead = part.starts_with(char::is_whitespace);
        if words.is_empty() {
            gap |= lead || part.ends_with(char::is_whitespace);
        } else {
            if !clean.is_empty() && (gap || lead) {
                clean.push(' ');
            }
            clean.push_str(&words);
            gap = part.ends_with(char::is_whitespace);
        }
    }
    cut(&clean, width)
}

/// `text` split into its code spans, kept whole with their backticks, and the text between them, each marked with
/// whether it is a code span. A backtick with no closing one is text.
fn code_split(text: &str) -> Vec<(&str, bool)> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let Some(close) = rest[open + 1..].find('`').map(|at| open + 1 + at) else {
            break;
        };
        if close == open + 1 {
            // Two backticks in a row make no code span, so the first is text.
            parts.push((&rest[..=open], false));
            rest = &rest[open + 1..];
            continue;
        }
        if open > 0 {
            parts.push((&rest[..open], false));
        }
        parts.push((&rest[open..=close], true));
        rest = &rest[close + 1..];
    }
    if !rest.is_empty() {
        parts.push((rest, false));
    }
    parts
}

/// The words of `text` on one line with lane ids, commit ids, branch names and repository paths removed, joined by
/// single spaces, Markdown links kept.
fn filtered(text: &str) -> String {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut kept: Vec<String> = Vec::with_capacity(tokens.len());
    let mut at = 0;
    while at < tokens.len() {
        let token = tokens[at];
        // Markdown links are kept for the page to format.
        if token.contains("](") {
            kept.push(token.to_owned());
            at += 1;
            continue;
        }
        let Some((start, end)) = peel(token) else {
            kept.push(token.to_owned());
            at += 1;
            continue;
        };
        let core = &token[start..end];
        let before = &token[..start];
        let after = &token[end..];
        if is_web(core) {
            kept.push(token.to_owned());
            at += 1;
            continue;
        }
        let lane_number = tokens.get(at + 1).is_some_and(|next| {
            let next = *next;
            peel(next).is_some_and(|(start, end)| {
                let next = &next[start..end];
                !next.is_empty() && next.bytes().all(|b| b.is_ascii_digit())
            })
        });
        if core.eq_ignore_ascii_case("lane") && lane_number {
            let next = tokens[at + 1];
            let next_after = peel(next).map_or("", |(_, end)| &next[end..]);
            if let Some(empty) = brackets(before, next_after) {
                kept.push(empty);
            }
            at += 2;
            continue;
        }
        let branch_name = tokens.get(at + 1).is_some_and(|next| {
            let next = *next;
            peel(next).is_some_and(|(start, end)| looks_branch_name(&next[start..end]))
        });
        if core.eq_ignore_ascii_case("branch") && branch_name {
            let next = tokens[at + 1];
            let next_after = peel(next).map_or("", |(_, end)| &next[end..]);
            if let Some(empty) = brackets(before, next_after) {
                kept.push(empty);
            }
            at += 2;
            continue;
        }
        if is_lane(core) || is_commit(core) || is_path(core) {
            if let Some(empty) = brackets(before, after) {
                kept.push(empty);
            }
            at += 1;
            continue;
        }
        kept.push(token.to_owned());
        at += 1;
    }
    kept.join(" ")
}

/// `clean` cut at a word boundary with `…` past `width` characters; empty at width 0.
fn cut(clean: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if clean.chars().count() <= width {
        return clean.to_owned();
    }
    let kept: String = clean.chars().take(width.saturating_sub(1)).collect();
    let keep = match kept.rfind(char::is_whitespace) {
        Some(space) if space > 0 => &kept[..space],
        _ => kept.as_str(),
    };
    format!("{}…", keep.trim_end())
}

/// The byte span of a token without the punctuation around it.
fn peel(token: &str) -> Option<(usize, usize)> {
    let (start, _) = token
        .char_indices()
        .find(|&(_, c)| c.is_alphanumeric() || matches!(c, '/' | '\\' | '~' | '.'))?;
    let (end_at, end_char) = token
        .char_indices()
        .rev()
        .find(|&(_, c)| c.is_alphanumeric() || matches!(c, '/' | '\\' | '~' | '_' | '-'))?;
    let end = end_at + end_char.len_utf8();
    (end > start).then_some((start, end))
}

/// The bracket characters around a token that is removed, so the brackets stay empty.
fn brackets(before: &str, after: &str) -> Option<String> {
    let open: String = before
        .chars()
        .filter(|c| matches!(c, '(' | '[' | '{'))
        .collect();
    let close: String = after
        .chars()
        .filter(|c| matches!(c, ')' | ']' | '}'))
        .collect();
    (!open.is_empty() || !close.is_empty()).then(|| format!("{open}{close}"))
}

/// Whether `core` is a web address, which stays as written.
fn is_web(core: &str) -> bool {
    core.get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        || core
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || core
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("www."))
}

/// Whether `core` reads as a branch name rather than an ordinary word after `branch`: it has a path mark or a digit,
/// or is a default branch name.
fn looks_branch_name(core: &str) -> bool {
    core.bytes()
        .any(|b| matches!(b, b'/' | b'\\' | b'-' | b'_' | b'.') || b.is_ascii_digit())
        || ["main", "master", "trunk", "develop"]
            .iter()
            .any(|name| core.eq_ignore_ascii_case(name))
}

/// Whether `core` is a lane id, such as `lane-example`.
fn is_lane(core: &str) -> bool {
    core.get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("lane-"))
        && core
            .get(5..)
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

/// Whether `core` is a commit id: 7 to 40 hex characters with at least one letter and one digit.
fn is_commit(core: &str) -> bool {
    (7..=40).contains(&core.len())
        && core.bytes().all(|b| b.is_ascii_hexdigit())
        && core.bytes().any(|b| b.is_ascii_alphabetic())
        && core.bytes().any(|b| b.is_ascii_digit())
}

/// Whether `core` names a repository path or file.
fn is_path(core: &str) -> bool {
    let path = match core.rsplit_once(':') {
        Some((head, tail))
            if !head.is_empty() && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) =>
        {
            head
        }
        _ => core,
    };
    if path.contains('/') || path.contains('\\') {
        return !path
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'/' | b'\\'));
    }
    let Some((stem, ext)) = path.rsplit_once('.') else {
        return false;
    };
    let ext_ok = (1..=6).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        && ext.bytes().any(|b| b.is_ascii_alphabetic());
    let stem_ok = stem.chars().count() >= 2
        && !stem.starts_with('.')
        && stem.chars().any(|c| c.is_ascii_alphabetic());
    ext_ok && stem_ok
}

/// Words an ordinary reader would not know from a post: agent and repository jargon.
const JARGON: &[&str] = &[
    "lane",
    "lanes",
    "worktree",
    "tree",
    "repo",
    "repository",
    "git",
    "gitconfig",
    "commit",
    "commits",
    "committed",
    "merge",
    "merged",
    "rebase",
    "branch",
    "branches",
    "push",
    "pushed",
    "pull",
    "diff",
    "hunk",
    "hunks",
    "insertion",
    "insertions",
    "deletion",
    "deletions",
    "test",
    "tests",
    "testing",
    "cargo",
    "lint",
    "typecheck",
    "eslint",
    "rust",
    "typescript",
    "reviewer",
    "review",
    "reviews",
    "reviewed",
    "verifier",
    "verify",
    "verified",
    "verification",
    "acceptance",
    "command",
    "commands",
    "exit",
    "exits",
    "brief",
    "briefs",
    "scope",
    "todo",
    "todos",
    "routine",
    "report",
    "reports",
    "reported",
    "symptom",
    "function",
    "functions",
    "module",
    "modules",
    "crate",
    "crates",
    "struct",
    "enum",
    "field",
    "fields",
    "param",
    "params",
    "default",
    "flag",
    "flags",
    "endpoint",
    "route",
    "schema",
    "queue",
    "queued",
    "land",
    "lands",
    "landing",
    "landed",
    "checkout",
    "probe",
    "probes",
    "grep",
    "json",
    "yaml",
    "toml",
    "sql",
    "sqlite",
    "http",
    "api",
    "cli",
    "css",
    "html",
    "js",
    "rs",
    "py",
    "swift",
    "principle",
    "principles",
    "token",
    "tokens",
    "prompt",
    "prompts",
    "co-authored-by",
    "build",
    "builds",
    "built",
    "binary",
    "binaries",
    "file",
    "files",
    "jsx",
    "tsx",
    "curl",
    "landable",
    "root",
    "symlink",
    "head",
    "base",
    "removal",
    "removals",
    "refactor",
    "refactored",
    "internal",
    "sha",
    "false",
    "true",
    "returns",
    "return",
    "decrement",
    "decrements",
    "increment",
    "increments",
    "helper",
    "helpers",
    "per-route",
    "routers",
    "li",
    "ul",
    "ol",
    "argv",
    "pid",
    "pids",
    "lsof",
    "kit",
    "kits",
    "non-null",
    "checkpoint",
    "checkpoints",
    "initializer",
    "initializers",
    "hidprofile",
    "playerawards",
    "row",
    "rows",
    "stranger-test",
    "resync",
    "runbook",
    "runbooks",
    "span",
    "spans",
    "holed",
    "docs",
    "doc",
    "documentation",
    "prune",
    "prunes",
    "clobber",
    "clobbers",
    "lock",
    "locks",
    "stamp",
    "stamps",
    "receiver-error",
    "field-format",
    "agent-setup",
    "black-a",
    "pin",
    "package",
    "packages",
    "script",
    "scripts",
    "guide",
    "guides",
    "installable",
    "loop",
    "loops",
    "serve",
    "generation",
    "generations",
    "lease",
    "daemon",
    "daemons",
    "peek",
    "peeked",
    "tool",
    "self-replace",
    "outside-placement",
    "receiver",
    "trailer",
    "trailers",
    "unit",
    "units",
    "always-apply",
    "index",
    "heading",
    "headings",
    "routing",
    "root-cause",
    "rule",
    "rules",
    "seat",
    "seats",
    "proof",
    "framing",
    "request",
    "requests",
    "first-request",
];

/// Whether `text` says in plain words what the user gets or what was found: a capital first letter, four or more
/// words, and no code, paths, ids, punctuation markup, digits or agent jargon.
pub fn plain(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || !text.chars().next().is_some_and(char::is_uppercase) {
        return false;
    }
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.len() < 4 || text.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }
    if text.chars().any(|c| {
        matches!(
            c,
            '`' | ':'
                | '/'
                | '\\'
                | '<'
                | '>'
                | '{'
                | '}'
                | '['
                | ']'
                | '='
                | '#'
                | '|'
                | '*'
                | '_'
                | '→'
                | '('
                | ')'
        )
    }) {
        return false;
    }
    let lower = text.to_lowercase();
    if [
        "do not",
        "nothing ",
        "not ",
        "no ",
        "i did not",
        "i have not",
        "review pass",
    ]
    .iter()
    .any(|start| lower.starts_with(start))
        || lower.contains("cannot go on")
        || [
            "not run",
            "was not",
            "were not",
            "no other",
            "sent to",
            "on main",
            "the new parts",
            "public beta",
            "no real",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase))
    {
        return false;
    }
    tokens.iter().all(|token| plain_token(token))
}

/// Whether one word of a plain text is fit for the user: no lane id, commit id, path, code-like camel case, shouted
/// word, dotted name or agent jargon.
fn plain_token(token: &str) -> bool {
    let core = peel(token).map_or(token, |(start, end)| &token[start..end]);
    let camel = core
        .as_bytes()
        .windows(2)
        .any(|pair| pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase());
    let uppercase_run = core
        .as_bytes()
        .windows(2)
        .any(|pair| pair[0].is_ascii_uppercase() && pair[1].is_ascii_uppercase());
    let lone_letter = core.len() == 1
        && core
            .bytes()
            .all(|b| b.is_ascii_alphabetic() && !matches!(b, b'a' | b'A' | b'I'));
    let shouting = |word: &str| word.len() >= 2 && word.bytes().all(|b| b.is_ascii_uppercase());
    let plural_shouting = core.strip_suffix('s').is_some_and(shouting);
    !(is_lane(core)
        || is_commit(core)
        || is_path(core)
        || camel
        || uppercase_run
        || core.contains('.')
        || lone_letter
        || shouting(core)
        || plural_shouting)
        && !JARGON.contains(&core.to_lowercase().as_str())
}

/// Returns the first plain sentence of `text` and the rest of `text` after it as stored (Markdown kept).
/// A sentence ends at `.`, `!` or `?` followed by whitespace or the end of the text; table rows, headings, quotes
/// and sentences failing `plain` are skipped.
pub fn plain_split(text: &str) -> Option<(String, &str)> {
    let mut start = 0;
    for (i, c) in text.char_indices() {
        let end = i + c.len_utf8();
        if matches!(c, '.' | '!' | '?')
            && text[end..].chars().next().is_none_or(|next| next.is_whitespace())
        {
            let normalized = text[start..end].split_whitespace().collect::<Vec<_>>().join(" ");
            if !normalized.starts_with('|')
                && !normalized.contains(" | ")
                && !normalized.starts_with('#')
                && !normalized.starts_with('>')
                && plain(&normalized)
            {
                return Some((normalized, &text[end..]));
            }
            start = end;
        }
    }
    if text[start..].trim().is_empty() {
        return None;
    }
    let normalized = text[start..].split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.starts_with('|')
        || normalized.contains(" | ")
        || normalized.starts_with('#')
        || normalized.starts_with('>')
        || !plain(&normalized)
    {
        return None;
    }
    Some((normalized, ""))
}

/// Phrases that make a sentence about the list or the report itself, never the job's result.
const META_PHRASES: [&str; 15] = [
    "todo item",
    "todo list",
    "all todo",
    "all tasks",
    "all items",
    "checklist",
    "full report",
    "previous message",
    "report above",
    "report below",
    "summary of the finished",
    "the summary above",
    "delivered in",
    "nothing else to add",
    "as above",
];

/// Whether `s` is a sentence about the list or the report itself rather than the job's result: one of `META_PHRASES`,
/// or a short sentence that opens with `all` and says it is complete, done or finished.
pub fn is_meta_sentence(s: &str) -> bool {
    let lower = s.to_lowercase();
    META_PHRASES.iter().any(|phrase| lower.contains(phrase))
        || lower.starts_with("all ")
            && s.split_whitespace().count() <= 8
            && ["complete", "done", "finished"]
                .iter()
                .any(|word| lower.contains(word))
}

/// The sentences of a lane report that say what the work was, at most `max` of them, each cleaned with `summary` at
/// 220 characters. Quoted, table and verdict lines, sentences `is_meta_sentence` calls the report's own, status lines
/// about the lane's git state, sentences of fewer than four words or no letters, and sentences with a lane or commit id
/// are left out. Prefer sentences that pass `plain` unless a result heading (such as `What changed` or `Summary`)
/// has a qualifying opening sentence on an earlier line. In that case use the opening sentences under result headings.
/// If neither group has a sentence, use the first remaining cleaned sentences.
pub fn result_sentences(text: &str, max: usize) -> Vec<String> {
    let mut preferred: Vec<String> = Vec::new();
    let mut preferred_line: Option<usize> = None;
    let mut first_preferred = usize::MAX;
    let mut first_passing = usize::MAX;
    let mut passing: Vec<String> = Vec::new();
    let mut others: Vec<String> = Vec::new();
    let mut fenced = false;
    let mut wanted = false;
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || line.starts_with('|') || line.starts_with('>') || line.contains(" | ") {
            continue;
        }
        if let Some(heading) = line.strip_prefix('#') {
            wanted = result_heading(heading.trim_start_matches('#').trim());
            preferred_line = None;
            continue;
        }
        let mut line = line;
        if let Some((_, tail)) = bold_heading(line) {
            wanted = true;
            preferred_line = None;
            if tail.is_empty() || tail.starts_with('(') {
                continue;
            }
            line = tail;
        }
        let line = strip_lead(line);
        if is_verdict_lead(line) {
            continue;
        }
        let cleaned = line
            .replace("**", "")
            .replace("__", "")
            .replace('*', "")
            .replace('`', "");
        for (at, raw) in sentences(&cleaned).into_iter().enumerate() {
            let clean = result_clean(raw);
            if clean.split_whitespace().count() < 4
                || !clean.chars().any(char::is_alphabetic)
                || clean.split_whitespace().any(|token| {
                    let core = peel(token).map_or(token, |(start, end)| &token[start..end]);
                    is_lane(core) || is_commit(core)
                })
                || is_meta_sentence(&clean)
                || is_status_sentence(&clean)
            {
                continue;
            }
            if wanted && at == 0 && preferred_line.is_none_or(|first| first == number) {
                preferred_line = Some(number);
                first_preferred = first_preferred.min(number);
                if !preferred.contains(&clean) {
                    preferred.push(clean.clone());
                }
            }
            let pool = if plain(&clean) {
                first_passing = first_passing.min(number);
                &mut passing
            } else {
                &mut others
            };
            if !pool.contains(&clean) {
                pool.push(clean);
            }
        }
    }
    let pool = if first_preferred < first_passing {
        preferred
    } else if !passing.is_empty() {
        passing
    } else {
        others
    };
    pool.into_iter().take(max).collect()
}

/// Whether a heading names the part of a report that says what the work did: `What changed`, `What was built`,
/// `What it does`, `Summary`, or the like.
fn result_heading(heading: &str) -> bool {
    let heading = heading.to_lowercase();
    [
        "what changed",
        "what was built",
        "what i built",
        "what i did",
        "what it does",
        "what it now does",
        "what this does",
        "what was done",
        "what was broken",
        "what's new",
        "what now happens",
        "summary",
        "result",
        "what you get",
    ]
    .iter()
    .any(|phrase| heading.contains(phrase))
}

/// A line that is a bold Markdown label standing as a heading, such as `**What changed**` or `**What I built.**`: the
/// label without its marks and trailing full stop.
fn bold_heading(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("**")?;
    let end = rest.find("**")?;
    let label = rest[..end].trim().trim_end_matches('.').trim();
    let tail = rest[end + 2..].trim();
    if !result_heading(label) || (!tail.is_empty() && !tail.starts_with('(') && !tail.starts_with(char::is_uppercase)) {
        return None;
    }
    Some((label, tail))
}

/// `raw` sentence as plain text for a post: Markdown emphasis, code marks and wrapping quotes dropped, and a trailing
/// clause about a file or a path left out. A sentence with no leading clause left is kept whole.
fn result_clean(raw: &str) -> String {
    let text = raw
        .replace("**", "")
        .replace("__", "")
        .replace('*', "")
        .replace('`', "")
        .replace('"', "")
        .replace(['“', '”'], "");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text.trim_matches(|c: char| c == ':' || c == ',' || c == ';');
    let mut kept: Vec<&str> = Vec::new();
    for clause in text.split(", ") {
        let about_a_file = clause.split_whitespace().any(|token| {
            let core = peel(token).map_or(token, |(start, end)| &token[start..end]);
            is_path(core)
                || is_lane(core)
                || is_commit(core)
                || token.contains('(')
                || token.contains('[')
                || token.contains('{')
                || token.contains('/')
        });
        if about_a_file {
            break;
        }
        kept.push(clause);
    }
    if kept.is_empty() {
        cut(text, 220)
    } else {
        let cut_short = kept.len() < text.split(", ").count();
        let mut clean = summary(&kept.join(", "), 220);
        if cut_short
            && !clean.ends_with(['.', '!', '?', '…'])
            && clean.chars().count() < 220
        {
            clean.push('.');
        }
        clean
    }
}

/// Whether `s` is about the lane's git state rather than the job's result: nothing pushed, not merged, no gate run.
fn is_status_sentence(s: &str) -> bool {
    let lower = s.to_lowercase();
    [
        "nothing pushed",
        "pushed or published",
        "not merged",
        "no gate run",
        "not pushed",
        "queued",
        "superseded",
        "origin/main",
        "commits on",
        "branch:",
        "now on main",
        "on top of",
        "text-only change",
        "this head is not compiled",
        "clean tree",
        "tree unchanged",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

/// `line` without the Markdown heading mark, bullet or numbered-list mark it opens with.
fn strip_lead(line: &str) -> &str {
    let mut rest = line.trim_start_matches('#').trim_start();
    if let Some(item) = rest.strip_prefix("- ").or_else(|| rest.strip_prefix("* ")) {
        return item.trim_start();
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        if let Some(item) = rest[digits..].strip_prefix(". ") {
            rest = item.trim_start();
        }
    }
    rest
}

/// Whether `line` opens with a verdict word of a lane's report: `READY`, `ROUTINE` or `BLOCKED`, or is a reviewer or
/// verifier's labelled line.
fn is_verdict_lead(line: &str) -> bool {
    if matches!(
        line.split(|c: char| !c.is_alphanumeric())
            .find(|word| !word.is_empty()),
        Some("READY" | "ROUTINE" | "BLOCKED")
    ) {
        return true;
    }
    let lower = line.to_ascii_lowercase();
    ["verifier:", "reviewer:", "reviewers:"]
        .iter()
        .any(|label| lower.starts_with(label))
}

/// `text` split into its sentences: each ends after a `.`, `!` or `?` that is followed by whitespace or the end.
fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if matches!(c, '.' | '!' | '?') && chars.peek().is_none_or(|(_, next)| next.is_whitespace())
        {
            let end = at + c.len_utf8();
            out.push(&text[start..end]);
            start = end;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// The title a job is shown under: `name` cleaned with `summary` when it reads as words (at least two, no digits,
/// no token `plain` rejects), else `goal` cleaned the same way when it has at least two words. `None` when neither does.
pub fn job_title(name: &str, goal: Option<&str>) -> Option<String> {
    let name = summary(name, TITLE);
    if name.split_whitespace().count() >= 2
        && !name.chars().any(|c| c.is_ascii_digit())
        && name.split_whitespace().all(plain_token)
    {
        return Some(name);
    }
    goal.map(|goal| summary(goal, TITLE))
        .filter(|goal| goal.split_whitespace().count() >= 2)
}

/// Whether `label` names a check job: any of its words is a review, test, lint, audit or diagnosis word.
pub fn helper_job(label: &str) -> bool {
    label
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| {
            [
                "typecheck",
                "lint",
                "linting",
                "eslint",
                "check",
                "checks",
                "checked",
                "checking",
                "review",
                "reviews",
                "reviewed",
                "reviewing",
                "audit",
                "audits",
                "diagnose",
                "diagnosis",
                "test",
                "tests",
                "testing",
                "verify",
                "verification",
                "verifier",
                "reviewer",
            ]
            .contains(&word)
        })
}

/// Whether a note is prior art or prior research, by its slug or its title.
pub fn prior_note(title: &str, slug: &str) -> bool {
    let slug = slug.to_lowercase();
    let title = title.to_lowercase();
    slug.contains("prior-art")
        || slug.contains("prior-research")
        || slug.starts_with("prior-")
        || slug.contains("-prior-")
        || slug.ends_with("-prior")
        || title.contains("prior art")
        || title.contains("prior research")
}

/// Whether `title` is only the folder slug in words: both reduce to the same lowercase alphanumeric words, and a
/// leading `YYYY-MM-DD-` date on the slug is ignored.
pub fn slug_title(title: &str, slug: &str) -> bool {
    fn words(text: &str) -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect()
    }
    let slug = dated(slug).unwrap_or(slug);
    let title = words(title);
    !title.is_empty() && title == words(slug)
}

/// `slug` without a leading `NNNN-NN-NN-` date, or `None` when it has none.
fn dated(slug: &str) -> Option<&str> {
    let bytes = slug.as_bytes();
    let dated = bytes.len() > 11
        && bytes[..10].iter().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 7) {
                *byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
        && bytes[10] == b'-';
    dated.then(|| &slug[11..])
}

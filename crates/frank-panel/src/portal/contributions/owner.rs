//! Give known work precedence over uncertainty, and never infer a pass from silence.
use super::github::ms;
use serde_json::{Value, json};

// GitHub reports an app account as a Bot author; the login suffixes cover a payload that leaves the type out.
fn bot(login: &str, kind: &str) -> bool {
    let name = login.to_ascii_lowercase();
    kind == "Bot" || name.ends_with("[bot]") || name.ends_with("-bot")
}

// The prose of a comment: code spans (of any backtick run), Markdown link targets and bare URLs
// are quoted text, not punctuation. A question mark right after a link stays.
fn prose(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            let mut n = 0;
            while i + n < chars.len() && chars[i + n] == '`' {
                n += 1;
            }
            let mut j = i + n;
            let mut closed = None;
            while j < chars.len() {
                if chars[j] == '`' {
                    let mut m = 0;
                    while j + m < chars.len() && chars[j + m] == '`' {
                        m += 1;
                    }
                    if m == n {
                        closed = Some(j + m);
                        break;
                    }
                    j += m;
                } else {
                    j += 1;
                }
            }
            out.push(' ');
            i = closed.unwrap_or(i + n);
            continue;
        }
        if c == ']' && i + 1 < chars.len() && chars[i + 1] == '(' {
            let mut j = i + 2;
            let mut depth = 1usize;
            while j < chars.len() && depth > 0 {
                match chars[j] {
                    '\\' => j += 1,
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            out.push(']');
            i = j;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out.split_whitespace()
        .filter_map(|word| {
            let cut = word.find("://").map(|at| {
                let start = word[..at].rfind(|ch: char| !"([<".contains(ch)).map_or(0, |p| p + 1);
                &word[..start]
            });
            let kept = cut.unwrap_or(word);
            (!kept.is_empty()).then_some(kept)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// A question asks the reader to decide; a bare "which" in "a stub, which cannot show" does not.
fn question(text: &str) -> bool {
    let text = prose(text);
    [
        "?",
        "should we",
        "do you want",
        "which one",
        "which option",
        "which approach",
        "which way",
        "which do you",
        "do you prefer",
        "would you prefer",
        "if you prefer",
        "would you",
        "could you clarify",
        "your thoughts",
        "thoughts?",
        "ok to",
        "your call",
        "your choice",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
}

// A sentence ends after . ! ? or a newline; the punctuation stays with it so a question still reads as one.
// A full stop between two word characters (v1.2, a filename) is not a sentence end.
fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, ch) in text.char_indices() {
        let end = i + ch.len_utf8();
        let split = match ch {
            '\n' | '!' | '?' => true,
            '.' => !text[end..].chars().next().is_some_and(|next| next.is_ascii_alphanumeric()),
            _ => false,
        };
        if split {
            out.push(&text[start..end]);
            start = end;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

// Shorten a word so "removed" matches "remove" and "tests" matches "test".
fn stem(word: &str) -> &str {
    for suffix in ["ing", "ed", "es", "s"] {
        if word.len() > suffix.len() + 2
            && word.ends_with(suffix)
            && !(suffix == "s" && word.ends_with("ss"))
        {
            return &word[..word.len() - suffix.len()];
        }
    }
    if word.len() > 4 && word.ends_with('e') {
        return &word[..word.len() - 1];
    }
    word
}

fn stop(word: &str) -> bool {
    matches!(
        word,
        "the" | "and" | "for" | "with" | "that" | "this" | "from" | "into" | "have" | "has"
            | "had" | "are" | "was" | "were" | "will" | "would" | "should" | "could" | "can"
            | "your" | "our" | "not" | "but" | "all" | "any" | "one" | "only" | "also"
            | "about" | "after" | "before" | "when" | "what" | "which" | "where" | "while"
            | "there" | "their" | "them" | "then" | "than" | "does" | "did" | "doing" | "use"
            | "using" | "used" | "make" | "made" | "need" | "needs" | "just" | "like" | "more"
            | "most" | "some" | "such" | "very" | "here" | "each" | "other" | "please"
            | "thanks" | "thank" | "been" | "being" | "over" | "under" | "between" | "you"
    )
}

fn stems(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|word| word.len() >= 4 && !stop(word))
        .map(|word| stem(&word).to_owned())
        .filter(|word| word.len() >= 4)
        .collect()
}

// An answer cue: a leading yes/no, or an action word that says the question was acted on.
// A bare verb in a merge note ("resolved by taking upstream's file") or a noun after a
// determiner ("the update changes the parser") is not one. Pushed only counts when the
// sentence also names the action the question asked for: a pushed reproducer is not a fix.
fn cue(sentence: &str, asked_push: bool) -> bool {
    const WORDS: [&str; 12] = [
        "fix", "remov", "address", "add", "updat", "push", "reword", "agre", "done", "answer",
        "reply", "repli",
    ];
    let word: String = sentence
        .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    if matches!(word.as_str(), "yes" | "no" | "both" | "neither") {
        return true;
    }
    if sentence.contains("will do")
        || sentence.contains("good catch")
        || sentence.contains("done in")
        || sentence.contains("no longer")
    {
        return true;
    }
    let acted = sentence
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .any(|token| {
            let stem = stem(token);
            stem != "push" && WORDS.contains(&stem)
        });
    let mut previous = "";
    for token in sentence.split(|c: char| !c.is_ascii_alphanumeric()) {
        if token.is_empty() {
            continue;
        }
        let named = matches!(
            previous,
            "the" | "a" | "an" | "this" | "that" | "its" | "their" | "his" | "her" | "our"
                | "your" | "my" | "those" | "these" | "some" | "any" | "every" | "no"
        );
        let word = stem(token);
        if !named && WORDS.contains(&word) && (word != "push" || acted || asked_push) {
            return true;
        }
        previous = token;
    }
    false
}

// A reply sentence that asks something of its own, with or without a final question mark:
// it opens with an interrogative phrase.
fn clarification(sentence: &str) -> bool {
    let prose = prose(sentence);
    if prose.contains('?') {
        return true;
    }
    let lead = prose.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
    [
        "do you",
        "does it",
        "did you",
        "should we",
        "should i",
        "would you",
        "could you",
        "can you",
        "will you",
        "are you",
        "have you",
        "which",
        "what should",
        "what is",
        "what are",
        "what does",
        "what do",
        "what did",
        "what if",
        "what about",
        "where is",
        "where should",
        "where do",
        "where does",
        "when is",
        "when should",
        "when do",
        "when does",
        "why is",
        "why does",
        "why did",
        "why not",
        "how many",
        "how much",
        "how long",
        "how is",
        "how do",
        "how does",
        "how did",
        "how should",
        "how would",
        "how can",
        "is it",
        "is there",
        "are there",
        "who ",
    ]
    .iter()
    .any(|open| lead.starts_with(open))
}

// A later word from the author answers a question only when one sentence of it carries an
// answer cue and shares a content word with the question sentence it follows. A sentence that
// asks something of its own (ends in a real question mark) is a clarification, not an answer.
fn answers(asked_text: &str, reply: &str) -> bool {
    let mut asked: Vec<String> = sentences(asked_text)
        .into_iter()
        .filter(|sentence| question(sentence))
        .flat_map(stems)
        .collect();
    if asked.is_empty() {
        asked = stems(asked_text);
    }
    let asked_push = asked.iter().any(|word| word == "push");
    sentences(reply).into_iter().any(|sentence| {
        if clarification(sentence) {
            return false;
        }
        let shared: Vec<String> = stems(sentence)
            .into_iter()
            .filter(|word| asked.contains(word))
            .collect();
        !shared.is_empty() && cue(sentence, asked_push)
    })
}

fn nodes<'a>(connection: &'a Value, more: &str, incomplete: &mut bool) -> &'a [Value] {
    *incomplete |= connection["pageInfo"][more] != false || !connection["nodes"].is_array();
    connection["nodes"].as_array().map_or(&[], Vec::as_slice)
}

#[derive(Default)]
struct Discussion<'a> {
    question: bool,
    reply: bool,
    evidence: Option<(u64, &'a Value)>,
}

impl<'a> Discussion<'a> {
    // A reply in another review thread doesn't answer this one. In the top-level stream a
    // later word from the author counts as an answer only when it reads like one; "CI is running" is not an answer.
    fn read(
        &mut self,
        entries: impl Iterator<Item = &'a Value>,
        login: &str,
        incomplete: &mut bool,
        top_level: bool,
    ) {
        let mut comments = Vec::new();
        let mut answered = 0;
        let mut replies: Vec<(u64, String)> = Vec::new();
        for comment in entries {
            let Some(author) = comment["author"]["login"].as_str() else {
                *incomplete = true;
                continue;
            };
            if bot(author, comment["author"]["__typename"].as_str().unwrap_or_default()) {
                continue;
            }
            let Some(at) = ms(&comment["createdAt"]).or_else(|| ms(&comment["submittedAt"])) else {
                *incomplete = true;
                continue;
            };
            if login.eq_ignore_ascii_case(author) {
                if top_level {
                    let body = comment["body"].as_str().unwrap_or_default().to_ascii_lowercase();
                    replies.push((at, body));
                } else {
                    answered = answered.max(at);
                }
            } else {
                comments.push((at, comment));
            }
        }
        for (at, comment) in comments {
            if at <= answered {
                continue;
            }
            let Some(body) = comment["body"].as_str() else {
                *incomplete = true;
                continue;
            };
            let text = body.trim().to_ascii_lowercase();
            let plain = prose(&text);
            if top_level
                && replies
                    .iter()
                    .any(|(when, reply)| *when > at && answers(&plain, reply))
            {
                continue;
            }
            let asks = question(&text);
            if !asks
                && (text.is_empty()
                    || comment["state"] == "APPROVED"
                    || matches!(
                        text.trim_end_matches(['!', '.']),
                        "thanks"
                            | "thank you"
                            | "lgtm"
                            | "looks good"
                            | "looks good to me"
                            | "+1"
                            | "👍"
                    ))
            {
                continue;
            }
            if (asks && !self.question)
                || (asks == self.question && self.evidence.is_none_or(|e| at > e.0))
            {
                self.evidence = Some((at, comment));
            }
            self.question |= asks;
            self.reply |= !asks;
        }
    }
}

fn checks(rollup: &Value, incomplete: &mut bool) -> (&'static str, Option<String>) {
    if rollup.is_null() {
        return ("none", Some("No checks reported".into()));
    }
    let mut partial = false;
    let contexts = nodes(&rollup["contexts"], "hasNextPage", &mut partial);
    let mut pending = false;
    let mut failed = None;
    for check in contexts {
        let result = check["conclusion"]
            .as_str()
            .or_else(|| check["state"].as_str())
            .or_else(|| check["status"].as_str());
        match result {
            Some(
                "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED"
                | "STARTUP_FAILURE",
            ) => {
                let name = check["name"]
                    .as_str()
                    .or_else(|| check["context"].as_str())
                    .unwrap_or("Unnamed check");
                failed = Some(format!("Failed check: {name}"));
            }
            Some("SUCCESS" | "SKIPPED" | "NEUTRAL") => (),
            Some("IN_PROGRESS" | "PENDING" | "QUEUED" | "WAITING" | "REQUESTED" | "EXPECTED") => {
                pending = true
            }
            _ => partial = true,
        }
    }
    *incomplete |= partial;
    if failed.is_some() || matches!(rollup["state"].as_str(), Some("ERROR" | "FAILURE")) {
        (
            "failing",
            failed.or_else(|| Some("Failed check: name unavailable".into())),
        )
    } else if pending || matches!(rollup["state"].as_str(), Some("PENDING" | "EXPECTED")) {
        ("pending", Some("Checks running".into()))
    } else if contexts.is_empty() {
        ("none", Some("No checks reported".into()))
    } else if !partial && rollup["state"] == "SUCCESS" {
        ("passed", None)
    } else {
        *incomplete = true;
        ("unknown", None)
    }
}

pub(super) fn open(login: &str, pr: &Value, prepared: &Value) -> Value {
    let mut incomplete = pr["incomplete"] == true
        || !pr["isDraft"].is_boolean()
        || !pr["headRefOid"].is_string()
        || pr.get("reviewDecision").is_none();
    let (checks, check_note) = if let Some(rollup) = pr["commits"]["nodes"][0]["commit"]
        .get("statusCheckRollup")
        .or_else(|| pr.get("statusCheckRollup"))
    {
        checks(rollup, &mut incomplete)
    } else {
        incomplete = true;
        ("unknown", None)
    };
    let mut discussion = Discussion::default();
    let comments = nodes(&pr["comments"], "hasPreviousPage", &mut incomplete);
    let reviews = nodes(&pr["reviews"], "hasPreviousPage", &mut incomplete);
    discussion.read(comments.iter().chain(reviews), login, &mut incomplete, true);
    for thread in nodes(&pr["reviewThreads"], "hasNextPage", &mut incomplete) {
        if thread["isResolved"] == true {
            continue;
        }
        incomplete |= thread["isResolved"] != false;
        let entries = nodes(&thread["comments"], "hasPreviousPage", &mut incomplete);
        discussion.read(entries.iter(), login, &mut incomplete, false);
    }
    let mut fixes = Vec::new();
    let mut decisions = Vec::new();
    let mut unknowns = Vec::new();
    let conflict = pr["mergeable"] == "CONFLICTING";
    if conflict {
        fixes.push("Conflict on GitHub");
    } else if pr["mergeable"] != "MERGEABLE" {
        unknowns.push("Mergeability unknown");
    }
    if let Some(note) = check_note.as_deref() {
        if checks == "failing" {
            fixes.push(note);
        } else {
            unknowns.push(note);
        }
    }
    if pr["reviewDecision"] == "CHANGES_REQUESTED" {
        fixes.push("Requested change");
    }
    if discussion.question {
        decisions.push("A maintainer asked a question");
    }
    if discussion.reply {
        fixes.push("Reply needed on a comment");
    }
    if pr["isDraft"] == true {
        fixes.push("Draft not ready");
    }
    if prepared["headsDiffer"] == true {
        fixes.push("Local update differs");
    }
    for item in prepared["missing"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let item = item.to_ascii_lowercase();
        if item.contains("conflict") {
            if !conflict && !fixes.contains(&"Conflict noted locally") {
                fixes.push("Conflict noted locally");
            }
            continue;
        }
        let note = if item.contains("words") {
            "Own words needed"
        } else if item.contains("approval") {
            "Approval needed"
        } else if item.contains("choice") {
            "Choice needed"
        } else {
            let fix = if item.contains("check") {
                "Check not run"
            } else {
                "Local work missing"
            };
            if !fixes.contains(&fix) {
                fixes.push(fix);
            }
            continue;
        };
        if !decisions.contains(&note) {
            decisions.push(note);
        }
    }
    if prepared["recheck"] == true {
        fixes.push("Recheck proof base");
    }
    incomplete |= prepared["missingFile"] == true
        || (!prepared.is_null() && prepared["headsDiffer"].is_null());
    if incomplete {
        unknowns.push("Incomplete evidence");
    }
    let who = if !decisions.is_empty() {
        "you"
    } else if !fixes.is_empty() {
        "us"
    } else if !unknowns.is_empty() {
        "checking"
    } else {
        "maintainer"
    };
    let why = if who == "maintainer" {
        "Waiting for maintainer".into()
    } else if who == "checking" {
        unknowns.join(" · ")
    } else if who == "you" {
        fixes
            .iter()
            .take(1)
            .chain(decisions.iter().take(1))
            .copied()
            .collect::<Vec<_>>()
            .join(" · ")
    } else {
        fixes[..fixes.len().min(2)].join(" · ")
    };
    let notes: Vec<_> = fixes.into_iter().chain(decisions).chain(unknowns).collect();
    let compare = pr["repository"]["url"]
        .as_str()
        .zip(pr["headRefOid"].as_str())
        .zip(prepared["localHead"].as_str())
        .map(|((repo, a), b)| format!("{}/compare/{a}...{b}", repo.trim_end_matches('/')));
    json!({"number":pr["number"],"title":pr["title"],"url":pr["url"],"draft":pr["isDraft"],
        "createdAt":ms(&pr["createdAt"]), "updatedAt":ms(&pr["updatedAt"]), "who":who,"why":why,"notes":notes,
        "conflict":conflict,"checks":checks,"checkNote":check_note,"reviewDecision":pr["reviewDecision"],
        "prepared":!prepared.is_null(),"localHead":prepared["localHead"],"publishedHead":pr["headRefOid"],
        "headsDiffer":prepared["headsDiffer"],"proof":prepared["proof"],"compareUrl":compare,
        "evidence":{"checksUrl":pr["url"].as_str().map(|s| format!("{s}/checks")),
            "threadUrl":discussion.evidence.map(|e| &e.1["url"]), "commentAt":discussion.evidence.map(|e| e.0)}, "incomplete":incomplete})
}

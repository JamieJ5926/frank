use super::super::*;

/// Candidate producer texts fed to a python that reads its program from stdin, for the simple at
/// `at` in `simples`. The plain pipe case is the simple before it. A subshell producer's last
/// inner simple is retargeted to `End::Pipe` when `)` is piped (see parse.rs); a brace group
/// producer ends in a `}`. The simples back while their ends keep a group together are its body.
/// A producer whose words hold a substitution (`$(...)` or backticks, read as the `UNKNOWN`
/// placeholder) runs the substitution's commands; their words are candidates too. Each joined
/// body and each single simple in it is a candidate; the caller tests them all the same way.
/// Whether the producer feeding the python at `at` cannot be resolved with certainty: its words
/// hold an [`UNKNOWN`] token that no candidate already matched, or a redirect follows its group
/// close. Only consulted when the python reads its pipe program and no candidate matched.
pub(super) fn python_producer_uncertain(simples: &[Simple], at: usize) -> bool {
    let Some(prev_at) = prev_piped(simples, at) else {
        return false;
    };
    if group_redirected(simples, at, prev_at) {
        return true; // a group redirect: its target decides what reaches the pipe
    }
    producer_uncertain(simples, prev_at)
}

/// `prev_at` for `at`'s producer, skipping synthetic `:` redirect-only simples (each carries
/// `writes`) back to the simple it pipes; `None` when nothing pipes into `at`. The closer's
/// group redirect makes that group's candidates uncertain (case47); a redirect on the `:`
/// that takes stdout (`>/dev/null`) is the same fact (via `stdout_off`), while a `2>` redirect
/// leaving stdout on the pipe (case49) is not.
fn prev_piped(simples: &[Simple], at: usize) -> Option<usize> {
    let mut prev_at = at.checked_sub(1)?;
    while simples[prev_at].words.as_slice() == [":"] && !simples[prev_at].writes.is_empty() {
        prev_at = prev_at.checked_sub(1)?;
    }
    (simples[prev_at].end == End::Pipe).then_some(prev_at)
}

/// Whether a group redirect lies between the closer at `prev_at` and the python at `at`:
/// the redirect-only `:` simple sits between closer and python and carries a stdout-off
/// redirect (`{...;} >/dev/null | python3`, case47), or the closer simple itself is
/// stdout-off from a redirect read onto it after its close.
fn group_redirected(simples: &[Simple], at: usize, prev_at: usize) -> bool {
    simples[prev_at].group_close != 0
        && ((simples[prev_at].words.as_slice() == ["}"] && simples[prev_at].stdout_off)
            || (prev_at + 1 < at
                && (prev_at + 1..at).any(|i| simples[i].stdout_off && !simples[i].writes.is_empty())))
}

fn producer_uncertain(simples: &[Simple], last: usize) -> bool {
    let prev = &simples[last];
    if prev.group_close != 0 {
        let members = group_simples(simples, last);
        // Per segment (case59-62): a multi-stage segment reaches python through an inner pipe,
        // not one simple command, so it is uncertain unless its reaching stage is a `wc` sink
        // (counts only, never the consumed stages' text). A single-stage segment is certain
        // unless its one simple holds an unknown.
        return group_segments(simples, &members).iter().any(|segment| {
            if segment.len() > 1 {
                !segment.last().is_some_and(|&at| is_wc_sink(&simples[at]))
            } else {
                segment.last().is_some_and(|&at| !simples[at].stdout_off && any_unknown(&simples[at]))
            }
        });
    }
    any_unknown(prev)
}

/// `members` split into flow segments: simples linked by [`End::Pipe`], cut after each simple
/// ending any other way. A segment's last simple is the one whose stdout reaches the group's
/// stdout (the group emits every top-level segment in turn); earlier stages' stdout is consumed
/// by the next stage inside the segment.
fn group_segments(simples: &[Simple], members: &[usize]) -> Vec<Vec<usize>> {
    let mut segments: Vec<Vec<usize>> = Vec::new();
    for &at in members {
        let continues = segments
            .last()
            .and_then(|segment| segment.last())
            .is_some_and(|&prev| simples[prev].end == End::Pipe);
        if !continues {
            segments.push(Vec::new());
        }
        if let Some(segment) = segments.last_mut() {
            segment.push(at);
        }
    }
    segments
}

/// Whether `simple`'s program is `wc`: its stdout is counts, never its piped input's text, so a
/// multi-stage segment reaching python through `wc` is certain without any candidate.
fn is_wc_sink(simple: &Simple) -> bool {
    simple_words(simple).first().map(String::as_str) == Some("wc")
}

fn any_unknown(simple: &Simple) -> bool {
    // A `\0` from a substitution whose subs are all certain is resolved: the substitution text
    // was read and its inner simples checked (case48). Unknowns not backed by subs stay uncertain.
    let outer = !simple.subs.is_empty();
    (simple.words.iter().any(|word| unknown(word)) && !outer) || sub_unknown(simple)
}

fn sub_unknown(simple: &Simple) -> bool {
    simple.subs.iter().flatten().any(|inner| !inner.stdout_off && any_unknown(inner))
}

/// The simples of the group ending at `last`, earliest first; `push_group`'s walk back.
fn group_simples(simples: &[Simple], last: usize) -> Vec<usize> {
    let target = simples[last].group_close;
    let mut starts = Vec::new();
    let mut at = last;
    loop {
        starts.push(at);
        if at == 0
            || (target != 0 && simples[at].group_starts.contains(&target))
            || !matches!(simples[at].end, End::Paren | End::Seq | End::And | End::Or | End::Pipe | End::Bg)
        {
            break;
        }
        at -= 1;
    }
    starts.reverse();
    starts
}

pub(super) fn python_producer_candidates(simples: &[Simple], at: usize) -> Vec<String> {
    if prev_piped(simples, at).is_some_and(|prev_at| group_redirected(simples, at, prev_at)) {
        return Vec::new(); // group redirect (case47): only Ask, never a guessed Deny
    }
    python_producer_candidates_from(simples, at, 1)
}

fn python_producer_candidates_from(simples: &[Simple], at: usize, back: usize) -> Vec<String> {
    let mut out = Vec::new();
    let Some(prev_at) = at.checked_sub(back) else {
        return out;
    };
    let prev = &simples[prev_at];
    // Substitution producers: `echo $(printf "...write code...") | python3`, backticks included.
    // Only when prev really pipes into python: a substitution in an earlier simple runs before it.
    if prev.end == End::Pipe && !prev.stdout_off && prev.words.iter().any(|word| unknown(word)) {
        push_subs(&mut out, prev);
    }
    if prev.end == End::Pipe {
        // A synthetic `:` from a redirect-only simple after a piped group carries no producer text: look through it.
        if prev.words.as_slice() == [":"] && back == 1 && prev.group_close == 0 {
            if let Some(more) = prev_at.checked_sub(1).filter(|&before| simples[before].end == End::Pipe) {
                return python_producer_candidates_from(simples, at, at - more);
            }
        }
        // A group: `prev` closes one (a `{` group's `}` closer, or a piped subshell's
        // retargeted last inner simple). A lone group opener with no closer (a pipe inside
        // the group, at its first simple) is a plain candidate: `push_group` needs a target.
        if prev.group_close != 0 {
            push_group(simples, prev_at, &mut out);
        } else if !prev.stdout_off {
            push_candidate(&mut out, &prev.words);
        }
    }
    out
}

/// Candidates from `simple`'s substitutions: each substitution's words joined, and each of its
/// simples alone. A simple the parser ended at a parenthesis (`End::Paren`) was split there, so
/// the joined body puts a `(` back after its last word: `"$(printf \"open('f','w')\")"` reads
/// inside the substitution as a word cut at the `(` of `open(`, and joined without it the
/// candidate holds `open` with no parenthesis for the rule to match.
fn push_subs(out: &mut Vec<String>, simple: &Simple) {
    for sub in &simple.subs {
        let mut body: Vec<String> = Vec::new();
        for inner in sub {
            // A simple whose stdout is redirected away is not in the captured text the substitution yields.
            if inner.stdout_off {
                continue;
            }
            let mut words = simple_words(inner);
            if inner.end == End::Paren
                && let Some(last) = words.last_mut()
            {
                last.push('(');
            }
            body.extend(words);
        }
        if !body.is_empty() {
            out.push(body.join(" "));
        }
        for inner in sub {
            if !inner.stdout_off {
                push_candidate(out, &inner.words);
            }
        }
        // A substitution inside a substitution runs too, and nested as deep as the parser read.
        for inner in sub {
            push_subs(out, inner);
        }
    }
}

/// Push `words` past its leading assignments as one candidate, when any word remains.
fn push_candidate(out: &mut Vec<String>, words: &[String]) {
    let words = simple_words_prefix(words);
    if !words.is_empty() {
        out.push(words.join(" "));
    }
}

/// The words of `simple` past its leading assignments.
fn simple_words(simple: &Simple) -> Vec<String> {
    simple_words_prefix(&simple.words)
}

/// `simple`'s words without a trailing brace-group `}`: `["}"]` itself gives none, and a
/// simple whose last word is `}` gives the words before it. `None` when it is no brace closer.
fn unbraced(simple: &Simple) -> Option<Vec<String>> {
    (simple.group_close != 0
        && simple.words.last().map(String::as_str) == Some("}"))
    .then(|| simple_words_prefix(&simple.words[..simple.words.len() - 1]))
}

/// The words of `words` past its leading assignments.
fn simple_words_prefix(words: &[String]) -> Vec<String> {
    match words.iter().position(|word| !is_assignment(word)) {
        Some(from) => words[from..].to_vec(),
        None => Vec::new(),
    }
}

/// Candidates from the group ending at `simples[last]`: each simple in the group on its own and
/// all their words joined in order. The group is read back from `last` while each simple ends in
/// `Paren`, `Seq`, `And`, `Or`, `Pipe` or `Bg`; it stops before the first simple past that run, so a
/// plain pipe into an earlier stage is not widened into a candidate. A `}` closer (see
/// [`unbraced`]) contributes its words without the `}`; on the walk back it is still included
/// when the group starts there.
fn push_group(simples: &[Simple], last: usize, out: &mut Vec<String>) {
    // Walk back from `last` to the simple that began its group: one holding `last`'s
    // `group_close` id among its `group_starts` (nested opens before any simple each keep
    // their id, so the walk passes inner groups and stops only at the outer opener). A simple whose stdout is
    // redirected away never reaches the pipe, so it and its substitutions contribute nothing.
    let target = simples[last].group_close;
    let mut starts = Vec::new();
    let mut at = last;
    loop {
        starts.push(at);
        if at == 0
            || (target != 0 && simples[at].group_starts.contains(&target))
            || !matches!(simples[at].end, End::Paren | End::Seq | End::And | End::Or | End::Pipe | End::Bg)
        {
            break;
        }
        at -= 1;
    }
    // Only each flow segment's reaching stage (its last simple) can put text on the pipe:
    // earlier stages feed the next stage inside the group and are never python's input on their
    // own (cases 59, 61, 62). A segment reaching python through a `wc` sink contributes no
    // standalone candidate (its stdout is counts); such a segment still joins as before.
    // Substitutions are candidates only from a single-stage segment's reaching simple, the
    // same simples the plain path reads.
    let mut members = starts;
    members.reverse(); // `starts` walked back from `last`; segments read earliest first
    let mut joined: Vec<String> = Vec::new();
    for segment in group_segments(simples, &members) {
        let Some(&reaching) = segment.last() else { continue };
        let simple = &simples[reaching];
        if simple.stdout_off {
            continue;
        }
        let words = if reaching == last {
            unbraced(simple).unwrap_or_else(|| simple_words(simple))
        } else {
            simple_words(simple)
        };
        if words.is_empty() {
            continue;
        }
        if !(segment.len() > 1 && is_wc_sink(simple)) {
            out.push(words.join(" "));
        }
        joined.extend(words);
        if segment.len() == 1 && simple.words.iter().any(|word| unknown(word)) {
            push_subs(out, simple);
        }
    }
    if !joined.is_empty() {
        out.push(joined.join(" "));
    }
}

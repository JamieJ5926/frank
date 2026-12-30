/// The issue a brief states. The first `#N` on its first `ask: ` line wins (`ask: the user, asked 472
/// times, last 27 December (an earlier issue)`). Otherwise, outside fenced blocks: the first `#N` on a goal
/// line (`goal:`, or the line under `# Goal`), else the first line opening `Issue: #N`,
/// `Fixes|Closes|Resolves|Refs #N`, `Issue #N:` (text may follow) or `Issue #N` alone. A number
/// mentioned elsewhere gives `None`.
pub(crate) fn issue_of_brief(brief: &str) -> Option<i64> {
    if let Some(issue) = first_ask_line(brief).and_then(issue_on_ask_line) {
        return Some(issue);
    }
    let (mut fenced, mut under_goal, mut stated) = (false, false, None);
    for line in brief.lines().map(str::trim) {
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || line.is_empty() {
            continue;
        }
        let goal = if under_goal {
            Some(line)
        } else {
            after_keyword(line, "goal:")
        };
        under_goal = line == "# Goal";
        let named = goal.and_then(|text| text.split('#').skip(1).find_map(number));
        if let Some((issue, _)) = named {
            return Some(issue);
        }
        stated = stated.or_else(|| stated_issue(line));
    }
    stated
}

/// The issue whose `#N` an `ask: ` line names: the first `#N` on the line's text after `ask: `.
pub(crate) fn issue_on_ask_line(rest: &str) -> Option<i64> {
    rest.split('#').skip(1).find_map(number).map(|(issue, _)| issue)
}

/// The ask a brief serves: the number after `ask: ` on its first line that starts with that prefix.
/// `none`, or no such line, gives `None`.
pub(crate) fn ask_of_brief(brief: &str) -> Option<i64> {
    let rest = first_ask_line(brief)?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    rest[..digits].parse().ok()
}

/// The text after `ask: ` on the brief's first line that starts with that prefix.
fn first_ask_line(brief: &str) -> Option<&str> {
    brief.lines().find_map(|line| line.strip_prefix("ask: "))
}

/// The issue a trimmed line states by how it opens.
fn stated_issue(line: &str) -> Option<i64> {
    if let Some(rest) = after_keyword(line, "issue") {
        if let Some(after) = rest.strip_prefix(": #") {
            return number(after).map(|(issue, _)| issue);
        }
        let (issue, tail) = number(rest.strip_prefix(" #")?)?;
        return (tail.is_empty() || tail.starts_with(':')).then_some(issue);
    }
    ["fixes #", "closes #", "resolves #", "refs #"]
        .iter()
        .find_map(|keyword| number(after_keyword(line, keyword)?))
        .map(|(issue, _)| issue)
}

/// What follows `keyword` when `line` opens with it, ignoring ASCII case.
fn after_keyword<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    line.get(..keyword.len())?
        .eq_ignore_ascii_case(keyword)
        .then(|| line.get(keyword.len()..))?
}

/// The number `text` opens with and what follows it; `None` when the digits run into a word.
fn number(text: &str) -> Option<(i64, &str)> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let tail = text.get(digits..)?;
    if tail.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some((text.get(..digits)?.parse().ok()?, tail))
}

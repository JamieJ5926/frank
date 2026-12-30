//! Decision-model tasks: a closed set of typed labels a decision backend chooses among. The
//! backend sees one choice question whose options are the labels; the instructions text comes
//! from config, so the crate names no wording of its own.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow, bail, ensure};
use frank_judge::{Answer, Judge, Question};

/// The id of the one choice question each task asks.
const CHOICE_ID: &str = "label";

/// What a message from the user asks for. `Ask` and `Question` are the two that become todo items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassifyMessage {
    Ask,
    Acknowledgement,
    Question,
    Complaint,
    Decision,
    Other,
}

impl ClassifyMessage {
    pub const ALL: &'static [Self] = &[
        Self::Ask,
        Self::Acknowledgement,
        Self::Question,
        Self::Complaint,
        Self::Decision,
        Self::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Acknowledgement => "acknowledgement",
            Self::Question => "question",
            Self::Complaint => "complaint",
            Self::Decision => "decision",
            Self::Other => "other",
        }
    }
}

/// How a reply answers the message it replies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateReply {
    Answers,
    Ignores,
    Partial,
}

impl RateReply {
    pub const ALL: &'static [Self] = &[Self::Answers, Self::Ignores, Self::Partial];

    pub fn label(self) -> &'static str {
        match self {
            Self::Answers => "answers",
            Self::Ignores => "ignores",
            Self::Partial => "partial",
        }
    }
}

/// Asks the backend to choose one of `options` for `state`; returns the index it chose, below
/// `options.len()`, and the probability it gave that option, `None` when its answer gives none.
fn choose_index(
    judge: &dyn Judge,
    instructions: &str,
    state: &str,
    options: Vec<String>,
) -> Result<(usize, Option<f32>)> {
    let len = options.len();
    let question = Question::Choice {
        id: CHOICE_ID.to_owned(),
        text: instructions.to_owned(),
        options,
    };
    match judge.judge(state, &[question])?.as_slice() {
        [Answer::Choice { choice, probs, .. }] => {
            ensure!(
                *choice < len,
                "decision backend chose option {choice} of {len}"
            );
            Ok((*choice, probs.get(*choice).copied()))
        }
        _ => bail!("decision backend gave no choice"),
    }
}

/// Asks the backend to choose one of `all` for `state`, reading `instructions` as the question.
fn choose<T: Copy>(
    judge: &dyn Judge,
    instructions: &str,
    state: &str,
    all: &[T],
    label: fn(T) -> &'static str,
) -> Result<T> {
    let options = all.iter().map(|t| label(*t).to_owned()).collect();
    let (index, _) = choose_index(judge, instructions, state, options)?;
    Ok(all[index])
}

/// Whether an ask was addressed, parked or missed by a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskOutcome {
    Addressed,
    AddressedOrParked,
    Parked,
    Missed,
}

impl AskOutcome {
    pub const ALL: &'static [Self] = &[
        Self::Addressed,
        Self::AddressedOrParked,
        Self::Parked,
        Self::Missed,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Addressed => "addressed",
            Self::AddressedOrParked => "addressed-or-parked",
            Self::Parked => "parked",
            Self::Missed => "missed",
        }
    }

    pub fn is_done(self) -> bool {
        matches!(self, Self::Addressed)
    }
}

/// The outcome of an ask and the sentence of the reply that parked it, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskAnswer {
    pub outcome: AskOutcome,
    pub reason: Option<String>,
}

/// Splits `text` into sentences at each `\n`, and at each `.`, `!` or `?` that ends the text or is
/// followed by whitespace, so `file.rs` and `1.5` stay whole. Drops pieces shorter than 4 bytes and
/// repeats.
pub fn sentences(text: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut start = 0;
    for (i, c) in text.char_indices() {
        let ends = match c {
            '\n' => true,
            '.' | '!' | '?' => text[i + c.len_utf8()..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace),
            _ => false,
        };
        if ends {
            pieces.push(&text[start..i]);
            start = i + c.len_utf8();
        }
    }
    pieces.push(&text[start..]);

    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for piece in pieces {
        let trimmed = piece.trim();
        if trimmed.len() >= 4 && seen.insert(trimmed) {
            result.push(trimmed.to_owned());
        }
    }
    result
}

/// The judged state of an ask: the ask, the reply and the tool calls of the turn. No tool calls
/// is written as `none`.
pub fn ask_state(ask: &str, reply: &str, tools: &str) -> String {
    let tools = if tools.is_empty() { "none" } else { tools };
    format!("Ask:\n{ask}\n\nReply:\n{reply}\n\nTool calls in the turn:\n{tools}")
}

/// Decides whether `ask` was addressed, parked or missed by `reply`, and extracts the parking sentence.
pub fn ask_outcome(
    judge: &dyn Judge,
    instructions: &str,
    reason_instructions: &str,
    ask: &str,
    reply: &str,
    tools: &[String],
    max_reasons: usize,
) -> Result<AskAnswer> {
    let state = ask_state(ask, reply, &tools.join("\n"));

    let outcome_options: Vec<String> = AskOutcome::ALL
        .iter()
        .map(|o| o.label().to_owned())
        .collect();

    let mut questions = vec![Question::Choice {
        id: "outcome".to_owned(),
        text: instructions.to_owned(),
        options: outcome_options.clone(),
    }];

    let reply_sentences = sentences(reply);
    let candidate_reasons: Vec<String> = reply_sentences.into_iter().take(max_reasons).collect();

    let ask_reason = !candidate_reasons.is_empty();
    if ask_reason {
        let mut reason_options = candidate_reasons.clone();
        reason_options.push("none".to_owned());
        questions.push(Question::Choice {
            id: "reason".to_owned(),
            text: reason_instructions.to_owned(),
            options: reason_options,
        });
    }

    let answers = judge.judge(&state, &questions)?;
    let mut outcome_choice = None;
    let mut reason_choice = None;

    for answer in answers {
        match answer {
            Answer::Choice { id, choice, .. } => {
                if id == "outcome" {
                    outcome_choice = Some(choice);
                } else if id == "reason" {
                    reason_choice = Some(choice);
                }
            }
            _ => bail!("decision backend gave a non-choice answer"),
        }
    }

    let outcome_idx =
        outcome_choice.ok_or_else(|| anyhow!("decision backend gave no outcome answer"))?;
    ensure!(
        outcome_idx < outcome_options.len(),
        "decision backend chose option {outcome_idx} of {}",
        outcome_options.len()
    );
    let outcome = AskOutcome::ALL[outcome_idx];

    // The reason explains a parked ask and nothing else: an addressed or missed ask has none.
    let reason = if let Some(idx) = reason_choice {
        if idx < candidate_reasons.len() {
            (outcome == AskOutcome::Parked).then(|| candidate_reasons[idx].clone())
        } else if idx == candidate_reasons.len() {
            None
        } else {
            bail!(
                "decision backend chose option {idx} of {}",
                candidate_reasons.len() + 1
            );
        }
    } else {
        None
    };
    Ok(AskAnswer { outcome, reason })
}

/// The texts Frank's own source sends as a user message, each one constant in the crate that sends
/// it: the resume line after a daemon restart (`CONTINUE`, `frank-daemon` `lanes/runtime/resume.rs`),
/// the nudge after a stop without `yield` (`YIELD_NUDGE`, `frank-daemon` `lanes/runtime.rs`) and the
/// first repeat note (`GENTLE_REMINDER`, `frank-agent` `agent_loop.rs`).
const HARNESS_TEXTS: [&str; 4] = [
    "the daemon restarted; continue from where your transcript stops",
    "You stopped without calling yield. Call yield now with your final result, or keep working if you are not done.",
    "You stopped without calling yield. If your work is done, call yield with your result. If it is not, carry on with your next step.",
    "You are repeating the exact same tool call with identical arguments. Carefully analyze the previous result before calling again: if the task is not complete, try a different approach or different arguments instead of repeating the call.",
];

/// The openings of the harness texts that vary after the opening: the wake line of a lane whose run
/// ended with children or jobs outstanding (`WAKE`, `resume.rs`, the wording changed once), and the
/// repeat note that names the count and the arguments (`detailed_reminder`, `agent_loop.rs`).
const HARNESS_OPENINGS: [&str; 2] = [
    "This lane runs again after its last run ended with ",
    "Repeated tool call detected:\n",
];

/// The block the recall path puts in front of a typed message (`session_archive::search::recall_block`).
pub const SESSION_HISTORY_OPEN: &str = "<session-history>\n";
pub const SESSION_HISTORY_CLOSE: &str = "</session-history>\n";

/// The line the root chat puts above a typed message when the pre-reply step picks leaves to read
/// (`frank-runtime` `chat/pre_reply.rs`). The chat stores it as the first line of the user message,
/// and the ask writer strips it so only the user's own words are recorded.
pub const PRE_REPLY_LEAD: &str = "Read before replying: ";

/// Whether `message`, the whole text of one user message, is a line Frank's harness wrote rather than
/// one the user typed. The texts match the whole message; the wake, repeat and settled-lane (`spawn.rs`)
/// lines match their opening, the install-verdict line its shape, since their wording varies. The ask
/// record splits at `;`, so the resume line's halves match nothing. Only the recall block is harness;
/// typed text after it is the user's.
pub fn is_harness_line(message: &str) -> bool {
    let text = message.trim();
    let settled = text.starts_with("Lane ") && text.contains(" settled and its tmp dir ($TMPDIR)");
    if settled
        || is_install_verdict_line(text)
        || HARNESS_TEXTS.contains(&text)
        || HARNESS_OPENINGS.iter().any(|open| text.starts_with(open))
        || typed_text(message).starts_with("<system-notice>")
    {
        return true;
    }
    text.starts_with(SESSION_HISTORY_OPEN) && typed_text(message).is_empty()
}

/// Whether `text` is an install-verdict line: the current one `tools/post-install-verify.py:789` notifies,
/// `install <build>: fixes checked=<n> broken=<n> unused=<n>; rows in <out>; first: ...`, or the historic
/// `install <build>: fix <name> <verdict>; done_when exit <rc>: <out>`.
fn is_install_verdict_line(text: &str) -> bool {
    let old_shape = text.contains(": fix ") && text.contains("; done_when exit ");
    text.starts_with("install ") && (text.contains(": fixes checked=") || old_shape)
}

/// The folder of the playbook addresses the pre-reply step names.
const PLAYBOOK_ADDRESS_DIR: &str = "playbooks/";

/// The address the pre-reply step names the playbook `name` by, `playbooks/<name>.md`. `None` when the
/// name holds a space or a comma: its line could not be told from typed text, so it must not be written.
pub fn playbook_address(name: &str) -> Option<String> {
    let address = format!("{PLAYBOOK_ADDRESS_DIR}{name}.md");
    is_pre_reply_item(&address).then_some(address)
}

/// Whether `item` is one address the pre-reply step can write: a `scheme://` address or
/// `playbooks/<file>.md`.
fn is_pre_reply_item(item: &str) -> bool {
    let playbook = || {
        item.strip_prefix(PLAYBOOK_ADDRESS_DIR)
            .and_then(|file| file.strip_suffix(".md"))
            .is_some_and(|name| !name.is_empty() && !name.contains('/'))
    };
    !item.contains(|c: char| c.is_whitespace() || c == ',') && (item.contains("://") || playbook())
}

/// Whether `line`, the text after `PRE_REPLY_LEAD` up to its newline, is the list the pre-reply step
/// joins: `, `-separated leaf addresses. Any other text is the user's own, even when it starts with the lead.
fn is_pre_reply_list(line: &str) -> bool {
    line.split(',').all(|item| is_pre_reply_item(item.trim()))
}

/// The message after the recall block that opens it, untrimmed: the whole message when no block opens
/// it, and `None` when the block never closes.
fn past_recall_block(message: &str) -> Option<&str> {
    match message.trim_start().strip_prefix(SESSION_HISTORY_OPEN) {
        None => Some(message),
        Some(rest) => rest
            .find(SESSION_HISTORY_CLOSE)
            .map(|at| &rest[at + SESSION_HISTORY_CLOSE.len()..]),
    }
}

/// `message` without the recall blocks that open it and the newline after each (a resent message may
/// hold two), byte for byte otherwise. A block that never closes stays.
pub fn without_recall_block(message: &str) -> &str {
    let mut text = message;
    while text.starts_with(SESSION_HISTORY_OPEN) {
        let Some(after) = past_recall_block(text) else {
            break;
        };
        text = after.strip_prefix('\n').unwrap_or(after);
    }
    text
}

/// `message` as it was typed, for the input box and the picker rows: without its recall blocks and the
/// pre-reply line under them, its own whitespace kept.
pub fn own_text(message: &str) -> &str {
    let text = without_recall_block(message);
    match text.strip_prefix(PRE_REPLY_LEAD).and_then(|line| line.split_once('\n')) {
        Some((list, after)) if is_pre_reply_list(list) => after,
        _ => text,
    }
}

/// What the user typed in `message`: the message after the recall block in front of it and after the
/// pre-reply line (`PRE_REPLY_LEAD`) above it, trimmed. The block's closing tag is found in the
/// untrimmed text, so a block that ends the message still closes. A message whose block never closes
/// comes back trimmed.
pub fn typed_text(message: &str) -> &str {
    let Some(text) = past_recall_block(message) else {
        return message.trim();
    };
    let text = match text.trim_start().strip_prefix(PRE_REPLY_LEAD).and_then(|line| line.split_once('\n')) {
        Some((list, after)) if is_pre_reply_list(list) => after,
        _ => text,
    };
    text.trim()
}

/// What the user typed, for a message the archive checked for a pre-reply line (`pre_reply_checked` on its
/// row): the archive has already taken out any line the pre-reply step wrote, so only the recall block in
/// front of it is stripped.
pub fn typed_text_provenanced(message: &str) -> &str {
    past_recall_block(message).unwrap_or(message).trim()
}

/// The message an answer to an `ask` question arrives as: this opening, the question id, `: `, then one of
/// the bodies below (`answer_message`, `frank-tools-lanes` `tools/ask.rs`, with the `[tools.ask]` texts of
/// `assets/text/tools-agent.toml`).
pub const ANSWER_OPENING: &str = "Answer to question ";
const ANSWER_SELECTED: &str = "User selected: ";
const ANSWER_CUSTOM: &str = "User provided custom input:";
const ANSWER_LIST: &str = "User answers:\n";

/// The words the user typed in `text`, a message without its recall block, when it answers a question:
/// the custom input after a single answer's wording, or the `✎` words of a `User answers:` list, a line
/// each. `None` for an answer that only picks options, and for any text that is not such an answer.
pub fn answer_words(text: &str) -> Option<String> {
    let (_, body) = text.strip_prefix(ANSWER_OPENING)?.split_once(": ")?;
    let words = if let Some(list) = body.strip_prefix(ANSWER_LIST) {
        listed_words(list)
    } else {
        // A picked option stands on its own line above the custom input.
        let custom = match body.strip_prefix(ANSWER_SELECTED) {
            Some(picked) => picked.split_once('\n')?.1,
            None => body,
        };
        let typed = custom.strip_prefix(ANSWER_CUSTOM)?;
        match typed.strip_prefix('\n') {
            // Input of several lines is a block, each line indented by two spaces.
            Some(block) => block
                .split('\n')
                .map(|line| line.strip_prefix("  ").unwrap_or(line))
                .collect::<Vec<_>>()
                .join("\n"),
            None => typed.strip_prefix(' ')?.to_owned(),
        }
    };
    (!words.trim().is_empty()).then_some(words)
}

/// The typed words of the lines after `User answers:`: `<id>: ✎ <words>` or `<id>: <picked> + ✎ <words>`.
/// Typed words may run over several lines, so a line that does not open with an id (no whitespace in it)
/// goes on with the answer above it.
fn listed_words(list: &str) -> String {
    let mut words = Vec::new();
    let mut typing = false;
    for line in list.split('\n') {
        match line.split_once(": ") {
            Some((id, value)) if !id.contains(char::is_whitespace) => {
                let typed = value
                    .strip_prefix("✎ ")
                    .or_else(|| value.split_once(" + ✎ ").map(|(_, typed)| typed));
                typing = typed.is_some();
                words.extend(typed);
            }
            _ if typing => words.push(line.strip_prefix("  ").unwrap_or(line)),
            _ => {}
        }
    }
    words.join("\n")
}

/// The label of one message from the user.
pub fn classify(judge: &dyn Judge, instructions: &str, message: &str) -> Result<ClassifyMessage> {
    choose(
        judge,
        instructions,
        message,
        ClassifyMessage::ALL,
        ClassifyMessage::label,
    )
}

/// Whether `message` repeats one of `candidates`, the open messages of the same kind, and how sure
/// the backend is. Returns the index of the candidate it repeats and the probability the backend
/// gave that pick, or `None` when it repeats none. No candidates means no call. An answer with no
/// probability for its choice is an error.
pub fn repeat_scored(
    judge: &dyn Judge,
    instructions: &str,
    message: &str,
    candidates: &[&str],
) -> Result<Option<(usize, f32)>> {
    if candidates.is_empty() {
        return Ok(None);
    }
    let listed: String = candidates
        .iter()
        .enumerate()
        .map(|(i, candidate)| format!("\n[{}] {candidate}", i + 1))
        .collect();
    let state = format!("Message:\n{message}{listed}");
    let options = (1..=candidates.len())
        .map(|n| n.to_string())
        .chain(std::iter::once("none".to_owned()))
        .collect();
    let (index, probability) = choose_index(judge, instructions, &state, options)?;
    let probability = probability
        .ok_or_else(|| anyhow!("decision backend gave no probability for its choice {index}"))?;
    Ok((index < candidates.len()).then_some((index, probability)))
}

/// Whether `message` repeats one of `candidates`, the open messages of the same kind. Returns the
/// index of the candidate it repeats, or `None` when it repeats none. No candidates means no call.
pub fn repeat(
    judge: &dyn Judge,
    instructions: &str,
    message: &str,
    candidates: &[&str],
) -> Result<Option<usize>> {
    Ok(repeat_scored(judge, instructions, message, candidates)?.map(|(index, _)| index))
}

/// How `reply` answers `message`.
pub fn rate(
    judge: &dyn Judge,
    instructions: &str,
    message: &str,
    reply: &str,
) -> Result<RateReply> {
    let state = format!("Message:\n{message}\n\nReply:\n{reply}");
    choose(
        judge,
        instructions,
        &state,
        RateReply::ALL,
        RateReply::label,
    )
}

/// One principle a message may need loaded: its skill name and the description the judge reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrincipleLeaf<'a> {
    pub name: &'a str,
    pub description: &'a str,
}

/// The names of the principles the backend says `message` should have loaded, in leaf order.
/// One call asks one yes/no question per leaf; a yes is `p_yes >= threshold`.
pub fn principles(
    judge: &dyn Judge,
    instructions: &str,
    message: &str,
    leaves: &[PrincipleLeaf],
    threshold: f32,
) -> Result<Vec<String>> {
    if leaves.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen = HashSet::new();
    for leaf in leaves {
        ensure!(
            seen.insert(leaf.name),
            "principle `{}` is listed twice",
            leaf.name
        );
    }
    let questions: Vec<Question> = leaves
        .iter()
        .map(|leaf| Question::Noul {
            id: leaf.name.to_owned(),
            text: format!("{instructions}\n\n{}: {}", leaf.name, leaf.description),
        })
        .collect();
    let mut p_yes = HashMap::new();
    for answer in judge.judge(message, &questions)? {
        match answer {
            Answer::Noul { id, p_yes: value } => {
                p_yes.insert(id, value);
            }
            other => bail!("decision backend gave a non-yes/no answer: {other:?}"),
        }
    }
    leaves
        .iter()
        .filter_map(|leaf| match p_yes.get(leaf.name) {
            Some(value) if *value >= threshold => Some(Ok(leaf.name.to_owned())),
            Some(_) => None,
            None => Some(Err(anyhow!(
                "decision backend gave no answer for `{}`",
                leaf.name
            ))),
        })
        .collect()
}

/// The lines `frank decide principles` prints. `should <name>` for each yes, in leaf order. When
/// `named` or `reads` is given, `missed <name>` for a yes that neither text names, then
/// `extra <name>` for a no that `named` names. A name matches as a whole word.
pub fn principle_lines(
    leaves: &[PrincipleLeaf],
    yes: &[String],
    named: Option<&str>,
    reads: Option<&str>,
) -> Vec<String> {
    let is_yes = |leaf: &PrincipleLeaf| yes.iter().any(|name| name == leaf.name);
    let mut lines: Vec<String> = leaves
        .iter()
        .filter(|leaf| is_yes(leaf))
        .map(|leaf| format!("should {}", leaf.name))
        .collect();
    if named.is_none() && reads.is_none() {
        return lines;
    }
    let mentioned = |name: &str, text: Option<&str>| text.is_some_and(|t| names_word(t, name));
    lines.extend(
        leaves
            .iter()
            .filter(|leaf| is_yes(leaf))
            .filter(|leaf| !mentioned(leaf.name, named) && !mentioned(leaf.name, reads))
            .map(|leaf| format!("missed {}", leaf.name)),
    );
    lines.extend(
        leaves
            .iter()
            .filter(|leaf| !is_yes(leaf))
            .filter(|leaf| mentioned(leaf.name, named))
            .map(|leaf| format!("extra {}", leaf.name)),
    );
    lines
}

/// Whether `text` holds `name` with no word character on either side. Word characters are letters,
/// digits, `_` and `-`, so `principle-foo` does not match inside `principle-foobar`.
fn names_word(text: &str, name: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    text.match_indices(name).any(|(at, _)| {
        let before = text[..at].chars().next_back().is_none_or(|c| !is_word(c));
        let after = text[at + name.len()..]
            .chars()
            .next()
            .is_none_or(|c| !is_word(c));
        before && after
    })
}


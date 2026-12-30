//! The text rules' scan of a streaming reply. It costs in line with the new text: a bounded rule
//! searches only the window a new match can start in, and an unbounded one keeps its partial
//! matches between deltas and searches again only when a match can have ended in unsettled text.

use std::sync::OnceLock;

use regex_automata::nfa::thompson::{NFA, State, WhichCaptures};
use regex_automata::util::primitives::StateID;
use regex_syntax::hir::{Hir, HirKind};

use crate::agent::{StreamReach, StreamRule};
use crate::reply_quotes::Quotes;

/// How one rule is scanned.
pub(crate) enum Reach {
    /// The longest match, in bytes, any of the rule's conditions can make.
    Window(usize),
    /// A condition is unbounded: per condition, the automaton that follows its partial matches, or
    /// `None` when it cannot be built and the condition searches the whole reply.
    Carried(Vec<Option<NFA>>),
}

/// Each rule's `Reach`, parallel to `rules`, each built on the first reply that scans the rule.
pub(crate) fn reaches(rules: &[StreamRule]) -> Vec<OnceLock<Reach>> {
    rules.iter().map(|_| OnceLock::new()).collect()
}

fn rule_reach(rule: &StreamRule) -> Reach {
    let window = rule.conditions.iter().try_fold(0, |longest, condition| {
        let bound = parse(condition.pattern())?.properties().maximum_len()?;
        Some(longest.max(bound))
    });
    match window {
        Some(window) => Reach::Window(window),
        None => Reach::Carried(
            rule.conditions
                .iter()
                .map(|condition| automaton(condition.pattern()))
                .collect(),
        ),
    }
}

fn parse(pattern: &str) -> Option<Hir> {
    regex_syntax::Parser::new().parse(pattern).ok()
}

/// The automaton of `pattern` with its look-around assertions dropped, so it matches everything the
/// pattern matches and possibly more, and needs no text outside the bytes it has read.
fn automaton(pattern: &str) -> Option<NFA> {
    NFA::compiler()
        .configure(NFA::config().which_captures(WhichCaptures::None))
        .build_from_hir(&without_looks(parse(pattern)?))
        .ok()
}

fn without_looks(hir: Hir) -> Hir {
    match hir.into_kind() {
        HirKind::Empty | HirKind::Look(_) => Hir::empty(),
        HirKind::Literal(literal) => Hir::literal(literal.0),
        HirKind::Class(class) => Hir::class(class),
        HirKind::Repetition(mut repetition) => {
            *repetition.sub = without_looks(*repetition.sub);
            Hir::repetition(repetition)
        }
        HirKind::Capture(capture) => without_looks(*capture.sub),
        HirKind::Concat(subs) => Hir::concat(subs.into_iter().map(without_looks).collect()),
        HirKind::Alternation(subs) => {
            Hir::alternation(subs.into_iter().map(without_looks).collect())
        }
    }
}

/// One unbounded condition's partial matches, as far as the reply has been read.
#[derive(Default)]
struct Carry {
    /// The automaton states waiting for the next byte.
    live: Vec<StateID>,
    next: Vec<StateID>,
    stack: Vec<StateID>,
    /// Per automaton state, the `stamp` of the last set it joined.
    seen: Vec<u64>,
    stamp: u64,
    /// The bytes of the reply read.
    read: usize,
    /// Where the last, still open, line of the text read starts.
    line: usize,
    /// The last offset no partial match crossed: a search from it finds what one from 0 finds there.
    clean: usize,
    /// `clean` as it was when the open line started.
    settled: usize,
    /// The last offset a match of the automaton ended at.
    end: Option<usize>,
}

impl Carry {
    /// Reads the text past what was read before, and returns where to search the reply from, or
    /// `None` when no search can find anything the earlier ones did not. A match ending before the
    /// line that was open then starts, and the quoting of its start, can no longer change.
    fn feed(&mut self, nfa: &NFA, text: &str) -> Option<usize> {
        let (line, from) = (self.line, self.settled);
        if self.stamp == 0 {
            self.seen.resize(nfa.states().len(), 0);
            self.stamp = 1;
            if close(
                nfa,
                nfa.start_anchored(),
                &mut self.live,
                &mut self.stack,
                &mut self.seen,
                1,
            ) {
                self.end = Some(0);
            }
        }
        for (at, &byte) in text.as_bytes().iter().enumerate().skip(self.read) {
            self.stamp += 1;
            self.next.clear();
            let mut matched = false;
            for &id in &self.live {
                let to = match nfa.state(id) {
                    State::ByteRange { trans } => trans.matches_byte(byte).then_some(trans.next),
                    State::Sparse(sparse) => sparse.matches_byte(byte),
                    State::Dense(dense) => dense.matches_byte(byte),
                    _ => None,
                };
                if let Some(to) = to {
                    matched |= close(
                        nfa,
                        to,
                        &mut self.next,
                        &mut self.stack,
                        &mut self.seen,
                        self.stamp,
                    );
                }
            }
            let after = at + 1;
            // Taken before `clean` moves past the newline: a match ending on it can still depend
            // on the byte that follows.
            if byte == b'\n' {
                self.line = after;
                self.settled = self.clean;
            }
            if self.next.is_empty() && text.is_char_boundary(after) {
                self.clean = after;
            }
            // A match may start at any offset.
            matched |= close(
                nfa,
                nfa.start_anchored(),
                &mut self.next,
                &mut self.stack,
                &mut self.seen,
                self.stamp,
            );
            if matched {
                self.end = Some(after);
            }
            std::mem::swap(&mut self.live, &mut self.next);
        }
        self.read = text.len();
        self.end.is_some_and(|end| end >= line).then_some(from)
    }
}

/// Adds to `set` the byte-reading states reachable from `from` without a byte, and says whether a
/// match is reachable that way.
fn close(
    nfa: &NFA,
    from: StateID,
    set: &mut Vec<StateID>,
    stack: &mut Vec<StateID>,
    seen: &mut [u64],
    stamp: u64,
) -> bool {
    let mut matched = false;
    stack.push(from);
    while let Some(id) = stack.pop() {
        if seen[id.as_usize()] == stamp {
            continue;
        }
        seen[id.as_usize()] = stamp;
        match nfa.state(id) {
            State::ByteRange { .. } | State::Sparse(_) | State::Dense(_) => set.push(id),
            State::Look { next, .. } | State::Capture { next, .. } => stack.push(*next),
            State::Union { alternates } => stack.extend_from_slice(alternates),
            State::BinaryUnion { alt1, alt2 } => stack.extend([*alt1, *alt2]),
            State::Fail => {}
            State::Match { .. } => matched = true,
        }
    }
    matched
}

/// The scan of one reply: what it keeps between deltas.
pub(crate) struct RuleScan<'p> {
    reaches: &'p [OnceLock<Reach>],
    /// Per rule, one entry per condition of a carried rule, sized on the rule's first scan; empty
    /// for a windowed rule.
    carries: Vec<Vec<Carry>>,
    quotes: Quotes,
}

impl<'p> RuleScan<'p> {
    pub(crate) fn new(reaches: &'p [OnceLock<Reach>]) -> Self {
        Self {
            reaches,
            carries: reaches.iter().map(|_| Vec::new()).collect(),
            quotes: Quotes::default(),
        }
    }

    /// The first rule not yet fired this run whose condition matches `text`, with its reminder filled
    /// with the matched excerpt. A rule with no_tool_call_before is skipped once the turn has made a
    /// tool call; a skipped rule stays unfired. An Opening rule is not checked once a tool call has
    /// followed text in the reply (`closed`). `before` is the length `text` had before the latest
    /// delta, and every earlier delta of this reply went through this call. An unfired rule had no
    /// match in `text[..before]`, so a windowed rule's new match starts no earlier than
    /// `before - window`, and a carried rule searches only when `Carry::feed` says one can exist.
    pub(crate) fn match_rule(
        &mut self,
        rules: &[StreamRule],
        fired: &[bool],
        tool_called: bool,
        closed: bool,
        text: &str,
        before: usize,
    ) -> Option<(usize, String)> {
        let Self {
            reaches,
            carries,
            quotes,
        } = self;
        rules.iter().enumerate().find_map(|(index, rule)| {
            if fired[index]
                || (tool_called && rule.no_tool_call_before)
                || (closed && rule.reach == StreamReach::Opening)
            {
                return None;
            }
            // Any condition can match, so the shortest of them bounds what the rule needs in the text.
            let rule_min = rule.conditions.iter().map(|c| c.min_len()).min().unwrap_or(0);
            if rule_min > text.len() {
                return None;
            }
            let reach = reaches[index].get_or_init(|| rule_reach(rule));
            if let Reach::Carried(automata) = reach
                && carries[index].len() != automata.len()
            {
                carries[index] = automata.iter().map(|_| Carry::default()).collect();
            }
            let found = rule
                .conditions
                .iter()
                .enumerate()
                .find_map(|(at, condition)| {
                    let mut from = match reach {
                        Reach::Window(window) => before.saturating_sub(*window),
                        Reach::Carried(automata) => match &automata[at] {
                            Some(nfa) => carries[index][at].feed(nfa, text)?,
                            None => 0,
                        },
                    };
                    while !text.is_char_boundary(from) {
                        from -= 1;
                    }
                    if text.len().saturating_sub(from) < condition.min_len() {
                        return None;
                    }
                    let compiled = condition.regex(&rule.name)?;
                    // A match inside quoted text is not the reply's own claim: skip it and keep
                    // scanning, so the rule can still fire later on prose in the same reply.
                    loop {
                        let found = compiled.find_at(text, from)?;
                        if !quotes.is_quoted(text, found.start()) {
                            return Some(found);
                        }
                        let mut next = found.end().max(found.start() + 1);
                        while next < text.len() && !text.is_char_boundary(next) {
                            next += 1;
                        }
                        if next > text.len() {
                            return None;
                        }
                        from = next;
                    }
                })?;
            let matched = serde_json::to_string(found.as_str()).unwrap_or_default();
            Some((index, rule.reminder.replace("{matched}", &matched)))
        })
    }
}

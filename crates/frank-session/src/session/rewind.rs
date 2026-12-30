//! Turn rewind: move the leaf back to just before the Nth-from-last user turn on the active branch.
//! Source: earlier Frank release/crates/frank_session/src/rewind.rs (`truncate_at`, `RewindOutcome`).
//! The donor cuts an event log at a seq; this port moves the leaf of a session tree to a turn boundary.
//! The undo follows the reference implementation's `packages/core/src/session/revert.ts` (`stage`, `clear`,
//! `commit`): a rewind only marks where the session goes back to, and the next message makes it final.
//!
//! Nothing is taken out of the file. A rewind appends one `rewind` entry under its new leaf, naming the
//! leaf it left. A reopen, by an older Frank too, takes the last entry as its leaf, so it opens on the
//! rewound branch, and a crash before that one line lands leaves the session as it was.

use std::borrow::Cow;
use std::collections::HashSet;

use anyhow::{Result, anyhow, bail};
use frank_types::Message;

use super::entries::SessionEntry;
use super::store::{SessionManager, Tombstone};

/// The `customType` of the entry a rewind writes. Its content is the id of the leaf the rewind left.
const REWIND: &str = "rewind";
/// The `customType` of the entry an undo writes under the leaf it went back to, so a reopen opens there.
const REWIND_UNDONE: &str = "rewind_undone";

/// Whether a line that does not parse may be, or hold, a rewind record: it carries the mark, or it does not plainly
/// start as a record of another type than a rewind's own, `custom`. A torn last line (no newline) of a
/// `custom` record that already holds a whole `customType` other than a rewind's is not one either.
pub(crate) fn may_hold_rewind(line: &str) -> bool {
    if line.contains(r#""customType":"rewind"#) {
        return true;
    }
    let Some((kind, rest)) = line.strip_prefix(r#"{"type":""#).and_then(|rest| rest.split_once('"')) else {
        return true;
    };
    // An unescaped quote cannot sit inside a JSON string, so this match is the record's own key.
    let other_custom_type = || {
        rest.split_once(r#""customType":""#)
            .is_some_and(|(_, value)| value.contains('"'))
    };
    kind == "custom" && (line.ends_with('\n') || !other_custom_type())
}

/// Whether the entry is one a rewind or its undo wrote.
pub(super) fn is_rewind_record(entry: &SessionEntry) -> bool {
    rewound_from(entry).is_some() || custom_content(entry, REWIND_UNDONE).is_some()
}

/// The skipped line that leaves it unknown which turns a rewind took out, `None` when there is none.
/// `marked` says whether an entry that did parse is a rewind record. A line the load cut off is no
/// longer in the file, so it counts only when it may have been a rewind record itself.
pub(super) fn damaged_rewind(
    tombstones: &[Tombstone],
    marked: impl FnOnce() -> Result<bool>,
) -> Result<Option<&Tombstone>> {
    if let Some(damaged) = tombstones.iter().find(|tombstone| tombstone.may_rewind) {
        return Ok(Some(damaged));
    }
    match tombstones.iter().find(|tombstone| !tombstone.cut) {
        Some(damaged) if marked()? => Ok(Some(damaged)),
        _ => Ok(None),
    }
}

/// The seqs kept on and removed from the active branch by one rewind. The entries of the removed
/// seqs stay in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindOutcome {
    pub kept_seqs: Vec<usize>,
    pub removed_seqs: Vec<usize>,
}

/// A user message starts a turn, and so does a custom message other than a loop reminder, as in compaction.
fn is_user_turn(entry: &SessionEntry) -> bool {
    let SessionEntry::Message(entry) = entry else {
        return false;
    };
    match &entry.message {
        Message::User(_) => true,
        Message::Custom(custom) => !custom.is_loop_reminder(),
        _ => false,
    }
}

/// Whether the entry is conversation: a message, a `!` run or a summary. One of these after a rewind
/// makes that rewind final.
fn is_conversation(entry: &SessionEntry) -> bool {
    matches!(
        entry,
        SessionEntry::Message(_)
            | SessionEntry::BashExecution(_)
            | SessionEntry::Compaction(_)
            | SessionEntry::BranchSummary(_)
    )
}

/// The content of a `custom` entry of type `custom_type`, `None` for any other entry.
fn custom_content<'a>(entry: &'a SessionEntry, custom_type: &str) -> Option<&'a str> {
    let SessionEntry::Unknown(entry) = entry else {
        return None;
    };
    if entry.kind != "custom" || entry.rest.get("customType")?.as_str()? != custom_type {
        return None;
    }
    entry.rest.get("content")?.as_str()
}

/// The leaf a `rewind` entry left, `None` for any other entry.
fn rewound_from(entry: &SessionEntry) -> Option<&str> {
    custom_content(entry, REWIND)
}

impl SessionManager {
    /// Moves the leaf to just before the `turns`-th user turn from the end of the active branch;
    /// asking for more turns than the branch holds goes back to before the first entry. `turns` 0
    /// takes back the newest rewind instead.
    pub fn rewind(&mut self, turns: usize) -> Result<RewindOutcome> {
        self.adopt_file_tail_if_grown()?;
        if turns == 0 {
            return self.undo_rewind();
        }
        let branch = self.get_branch(None)?;
        let ids: Vec<String> = branch.iter().map(|entry| entry.id().to_owned()).collect();
        let user_positions: Vec<usize> = branch.iter().enumerate().filter(|(_, entry)| is_user_turn(entry)).map(|(index, _)| index).collect();
        let cut = if turns <= user_positions.len() {
            user_positions[user_positions.len() - turns]
        } else {
            0
        };
        let mut kept_seqs = self.seqs_of(&ids)?;
        // With no conversation to leave there is nothing to rewind, and nothing an undo could bring back.
        if !branch[cut..].iter().any(|entry| is_conversation(entry)) {
            return Ok(RewindOutcome {
                kept_seqs,
                removed_seqs: Vec::new(),
            });
        }

        let removed_seqs = kept_seqs.split_off(cut);
        let left = self.leaf_id().unwrap_or_default().to_owned();
        let keep = cut.checked_sub(1).map(|index| ids[index].as_str());
        self.move_and_mark(keep, REWIND, &left)?;
        Ok(RewindOutcome {
            kept_seqs,
            removed_seqs,
        })
    }

    /// Goes back to the leaf the newest rewind left, as long as nothing was sent since. Each further
    /// call takes back the rewind before that one.
    fn undo_rewind(&mut self) -> Result<RewindOutcome> {
        let from = self
            .get_branch(None)?
            .iter()
            .rev()
            .take_while(|entry| !is_conversation(entry))
            .find_map(|entry| rewound_from(entry).map(str::to_owned))
            // A fork copies the branch alone, so its `rewind` entry can name a leaf it does not hold.
            .filter(|id| self.seq_of(id).is_some())
            .ok_or_else(|| anyhow!("no rewind to undo: there was none, or the conversation went on after it"))?;
        let ids: Vec<String> = self.get_branch(Some(&from))?.iter().map(|entry| entry.id().to_owned()).collect();
        let kept_seqs = self.seqs_of(&ids)?;
        self.move_and_mark(Some(&from), REWIND_UNDONE, "")?;
        Ok(RewindOutcome {
            kept_seqs,
            removed_seqs: Vec::new(),
        })
    }

    /// Refuses anything that leaves the session when a line of its file, or of the file it was forked from,
    /// did not parse and a rewind may be involved: which turns that rewind took out cannot be told, so
    /// nothing is guessed.
    pub fn refuse_damaged_rewind(&self) -> Result<()> {
        if let Some(line) = self.header().rewind_doubt_line {
            bail!(
                "this session is a fork of one whose line {line} was damaged where a rewind may be involved, so there is no safe export or share of this fork, not from the chat either: delete every rewound turn and `rewindDoubtLine` in the first line from the file by hand first"
            );
        }
        match self.damaged_rewind()? {
            None => Ok(()),
            Some(Tombstone { line, cut: true, .. }) => bail!(
                "the torn last line (line {line}) of the session file was cut off when the file was opened and may have been a rewind record, so there is no safe export or share from this chat: delete every rewound turn from the file by hand, then open the session again"
            ),
            Some(Tombstone { line, .. }) => bail!(
                "line {line} of the session file is damaged and a rewind may be involved, so there is no safe export or share of this file, not from the chat either: delete the damaged line and every rewound turn from the file by hand first"
            ),
        }
    }

    /// The `rewindDoubtLine` a fork of this session carries.
    pub(super) fn rewind_doubt_line(&self) -> Result<Option<usize>> {
        Ok(match self.header().rewind_doubt_line {
            Some(line) => Some(line),
            None => self.damaged_rewind()?.map(|tombstone| tombstone.line),
        })
    }

    fn damaged_rewind(&self) -> Result<Option<&Tombstone>> {
        damaged_rewind(self.tombstones(), || Ok(self.entries()?.iter().any(|entry| is_rewind_record(entry))))
    }

    /// Every entry in file order but those a rewind left, for a page that leaves the session (`/share`,
    /// `/export`). A rewind that was not undone hides the first entry it dropped and everything under it,
    /// side branches included, since they follow from what was dropped. The active branch is always
    /// kept, so going back to a rewound turn shows it again. A `/tree` side branch that no rewind left
    /// stays.
    pub(crate) fn entries_without_rewound(&self) -> Result<Vec<Cow<'_, SessionEntry>>> {
        self.refuse_damaged_rewind()?;
        let entries = self.entries()?;
        // The rewinds still in force: the leaf each kept and the leaf it left.
        let mut rewinds: Vec<(Option<&str>, &str)> = Vec::new();
        for entry in &entries {
            if let Some(from) = rewound_from(entry) {
                rewinds.push((entry.parent_id(), from));
            } else if custom_content(entry, REWIND_UNDONE).is_some()
                && let Some(undone) = rewinds.iter().rposition(|(_, from)| entry.parent_id() == Some(*from))
            {
                rewinds.remove(undone);
            }
        }
        let mut dropped: HashSet<String> = HashSet::new();
        for (keep, from) in rewinds {
            let path = self.get_branch(Some(from))?;
            let first = match keep {
                Some(keep) => path.iter().position(|entry| entry.id() == keep).map(|index| index + 1),
                None => Some(0),
            };
            if let Some(entry) = first.and_then(|index| path.get(index)) {
                dropped.insert(entry.id().to_owned());
            }
        }
        if dropped.is_empty() {
            return Ok(entries);
        }
        // A parent is written before its children. A parent the file does not hold is a corrupt line,
        // and the entry goes the way of the one before it, as the branch walk bridges it.
        let mut seen: HashSet<&str> = HashSet::new();
        let mut previous = false;
        for entry in &entries {
            previous = dropped.contains(entry.id())
                || entry.parent_id().is_some_and(|parent| {
                    if seen.contains(parent) { dropped.contains(parent) } else { previous }
                });
            if previous {
                dropped.insert(entry.id().to_owned());
            }
            seen.insert(entry.id());
        }
        for entry in self.get_branch(None)? {
            dropped.remove(entry.id());
        }
        Ok(entries.into_iter().filter(|entry| !dropped.contains(entry.id())).collect())
    }

    fn seqs_of(&self, ids: &[String]) -> Result<Vec<usize>> {
        ids.iter()
            .map(|id| self.seq_of(id).ok_or_else(|| anyhow!("branch entry {id} has no seq")))
            .collect()
    }

    /// Moves the leaf to `to` and appends the `custom` entry that records the move there. A refused
    /// append leaves the leaf where it was.
    fn move_and_mark(&mut self, to: Option<&str>, custom_type: &str, content: &str) -> Result<()> {
        let left = self.leaf_id().map(str::to_owned);
        self.set_leaf(to)?;
        if let Err(error) = self.append_custom(custom_type, content) {
            self.set_leaf(left.as_deref())?;
            return Err(error);
        }
        Ok(())
    }

    fn set_leaf(&mut self, to: Option<&str>) -> Result<()> {
        match to {
            Some(id) => self.branch(id),
            None => {
                self.reset_leaf();
                Ok(())
            }
        }
    }
}

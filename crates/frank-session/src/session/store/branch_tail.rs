//! Reads that pick their entries by head, so only the bodies they use come back from the file.

use frank_types::handover::RoundRun;

use super::*;

impl SessionManager {
    /// The timestamp of the earliest message on the active branch, in Unix milliseconds, from the
    /// heads: no entry body is read. Excludes system messages and entries that enter no model
    /// context. `None` when the branch holds no message timestamp.
    pub fn branch_message_floor_ms(&self) -> Option<i64> {
        self.branch_back(None)
            .map(|index| &self.slots[index].head)
            .filter(|head| match head.kind {
                Kind::Message(Role::System) => false,
                Kind::Message(_) | Kind::Compaction | Kind::BranchSummary => true,
                Kind::BashExecution { exclude_from_context } => !exclude_from_context,
                _ => false,
            })
            .map(|head| head.timestamp_ms)
            .filter(|&at| at > 0)
            .min()
            .and_then(|at| i64::try_from(at).ok())
    }

    /// Whether a round is open on the branch at `at_ms`, in Unix milliseconds: what `RoundRun` answers
    /// once it has seen every message up to then, from the first. The walk goes back from the leaf and
    /// stops at the first message that settles the answer, so it reads only the newest bodies. A `!`
    /// run and a branch summary count as the user messages they are in the context.
    pub fn round_open_at(&self, at_ms: i64) -> Result<bool> {
        let at = u64::try_from(at_ms).unwrap_or(0);
        let mut file = None;
        // What the walk read since the last reply it read, newest first.
        let mut later: Vec<Message> = Vec::new();
        for index in self
            .branch_back(None)
            .skip_while(|&index| self.slots[index].head.timestamp_ms > at)
        {
            let reply = match self.slots[index].head.kind {
                Kind::Message(Role::Assistant) => true,
                Kind::Message(Role::User) | Kind::BranchSummary | Kind::BashExecution { .. } => {
                    false
                }
                _ => continue,
            };
            // A reply changes the round only through the messages after it.
            if reply && later.is_empty() {
                continue;
            }
            let entry = self.body_with(index, &mut file)?;
            // Position 1: only a compaction, which the walk leaves out, reads it.
            later.extend(context_messages(&entry, 1, None));
            let after = |open| {
                let mut run = RoundRun::starting(open);
                later.iter().rev().for_each(|message| run.see(message));
                run.open()
            };
            let open = after(true);
            if open == after(false) {
                return Ok(open);
            }
            // The reply set how its turn ended, so nothing before it changes what `later` did.
            if reply {
                later.clear();
            }
        }
        Ok(false)
    }

    /// The id of the newest user or custom message on the branch, read from the heads.
    pub fn last_user_entry_id(&self) -> Option<String> {
        self.branch_back(None)
            .map(|index| &self.slots[index].head)
            .find(|head| head.kind == Kind::Message(Role::User))
            .map(|head| head.id.to_string())
    }

    /// The end of the branch that `compaction::prepare` reads: from the first entry the newest
    /// compaction kept, or from that compaction when it kept none. The whole branch when there is
    /// no compaction. `tool_result_prune` entries are left out: they are not part of the
    /// conversation, and one written after a compaction must not make the branch look as if it had
    /// moved on from it.
    pub fn compaction_branch(&self) -> Result<Vec<Cow<'_, SessionEntry>>> {
        let branch = self.branch_slots(None);
        let newest = branch
            .iter()
            .rposition(|&index| self.slots[index].head.kind == Kind::Compaction);
        let start = newest.map_or(0, |compaction| {
            let first_kept = self.slots[branch[compaction]].head.first_kept.as_deref();
            branch[..compaction]
                .iter()
                .position(|&index| Some(&*self.slots[index].head.id) == first_kept)
                .unwrap_or(compaction)
        });
        let mut file = None;
        branch[start..]
            .iter()
            .filter(|&&index| self.slots[index].head.kind != Kind::ToolResultPrune)
            .map(|&index| self.body_with(index, &mut file))
            .collect()
    }

    /// The brief the lane was launched with: the first user message of the whole journal, with every
    /// `brief_amend` entry applied in order. Unlike `first_user_message` it does not read the context
    /// window, so a compaction summary (a user message too) does not stand in for the brief.
    pub fn original_brief(&self) -> Result<Option<String>> {
        let mut brief: Option<String> = None;
        let mut file = None;
        for (index, slot) in self.slots.iter().enumerate() {
            let wanted = match slot.head.kind {
                Kind::Message(Role::User) => brief.is_none(),
                Kind::BriefAmend => brief.is_some(),
                _ => false,
            };
            if !wanted {
                continue;
            }
            match &*self.body_with(index, &mut file)? {
                // A custom message has the user role in its head but is not the brief.
                SessionEntry::Message(message) => {
                    if let Message::User(user) = &message.message {
                        brief = Some(user_message_text(&user.content));
                    }
                }
                SessionEntry::BriefAmend(amend)
                    if brief.as_deref() == Some(amend.before.as_str()) =>
                {
                    brief = Some(amend.after.clone());
                }
                _ => {}
            }
        }
        Ok(brief)
    }
}

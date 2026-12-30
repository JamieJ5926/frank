//! The difference between two `frank.panel/1` documents.
//!
//! A feed subscriber that holds the last document it was sent needs only what changed since: the
//! daemon computes a [`PanelPatch`] from that document and the latest one, and the subscriber
//! applies it. A section the patch leaves out is the section the subscriber already holds.
//! `lanes`, `agents` and `sessions` are the sections that grow with the roster, so a patch carries
//! only the rows that differ, not the whole list. `inbox` grows with the store, so a subscriber
//! that asks for inbox rows is sent only the inbox rows that were added, changed or removed; one
//! that does not is sent the whole section.

use std::collections::HashMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{
    ActivityView, AgentInfo, AskRowView, BuildTicket, ContextFill, DetailInfo, DeviceInfo, ExtensionsView,
    GateReceipt, HarnessInfo, HookInfo, InboxLine, InboxView, IrcMessage, JobInfo, LandHead,
    LaneInfo, MachineInfo, MailView, ModelInfo, ModelsInfo, PanelState, PlanLimit, PoolView,
    ProjectInfo, ProviderBalance, ProviderInfo, ProxyView, QueueItemView, ReplyLine, RequestFailure, RuleView, SessionRowView, SessionState,
    SettingView, SpeedInfo, SubagentInfo, TodoPhaseView, TokenCounts, TokenUsage, UnitInfo,
    UsageInfo, WhereRuns, FleetInfo,
};

/// What a patch does to one optional section: leave it, remove it, or replace it. On the wire a
/// section the patch leaves alone is absent, a removed one is `null` and a replaced one is its new
/// value.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Change<T> {
    #[default]
    Keep,
    Clear,
    Set(T),
}

impl<T> Change<T> {
    pub fn is_keep(&self) -> bool {
        matches!(self, Change::Keep)
    }
}

impl<T: Serialize> Serialize for Change<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Change::Set(value) => value.serialize(serializer),
            Change::Keep | Change::Clear => serializer.serialize_none(),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Change<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Option::<T>::deserialize(deserializer)?.map_or(Change::Clear, Change::Set))
    }
}

impl<T: Clone + PartialEq> Change<T> {
    fn between(old: &Option<T>, new: &Option<T>) -> Self {
        if old == new {
            Change::Keep
        } else {
            new.clone().map_or(Change::Clear, Change::Set)
        }
    }
}

/// A list section as a patch carries it: the new length, and the rows that differ from the list
/// the subscriber holds, each with its index. A row appended past the old end is one of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rows<T> {
    pub len: usize,
    pub at: Vec<usize>,
    pub rows: Vec<T>,
}

impl<T: Clone + PartialEq> Rows<T> {
    fn between(old: &[T], new: &[T]) -> Self {
        let (at, rows) = new
            .iter()
            .enumerate()
            .filter(|(index, row)| old.get(*index) != Some(row))
            .map(|(index, row)| (index, row.clone()))
            .unzip();
        Rows {
            len: new.len(),
            at,
            rows,
        }
    }

    fn apply(self, held: &mut Vec<T>) -> Result<(), PatchError> {
        if self.at.len() != self.rows.len() {
            return Err(PatchError(
                "a rows patch names a different number of indexes and rows",
            ));
        }
        held.truncate(self.len);
        for (index, row) in self.at.into_iter().zip(self.rows) {
            match index.cmp(&held.len()) {
                std::cmp::Ordering::Less => held[index] = row,
                std::cmp::Ordering::Equal => held.push(row),
                std::cmp::Ordering::Greater => {
                    return Err(PatchError("a rows patch skips past the end of the list"));
                }
            }
        }
        if held.len() == self.len {
            Ok(())
        } else {
            Err(PatchError(
                "a rows patch leaves the list shorter than its length",
            ))
        }
    }
}

impl<T: Clone + PartialEq> Change<Rows<T>> {
    fn listed(old: &Option<Vec<T>>, new: &Option<Vec<T>>) -> Self {
        match (old == new, new) {
            (true, _) => Change::Keep,
            (false, None) => Change::Clear,
            (false, Some(new)) => Change::Set(Rows::between(old.as_deref().unwrap_or(&[]), new)),
        }
    }
}

/// A list as an edit of the list the subscriber holds: the held rows to remove, then the rows to
/// insert. The rows it names neither way stay, in their order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListPatch<T> {
    /// Ascending indexes of the held list to remove.
    #[serde(default = "Vec::new", skip_serializing_if = "Vec::is_empty")]
    pub drop: Vec<usize>,
    /// Ascending indexes in the resulting list where `rows` are inserted.
    #[serde(default = "Vec::new", skip_serializing_if = "Vec::is_empty")]
    pub at: Vec<usize>,
    #[serde(default = "Vec::new", skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<T>,
}

impl<T> Default for ListPatch<T> {
    fn default() -> Self {
        ListPatch {
            drop: Vec::new(),
            at: Vec::new(),
            rows: Vec::new(),
        }
    }
}

impl<T> ListPatch<T> {
    fn is_empty(&self) -> bool {
        self.drop.is_empty() && self.at.is_empty() && self.rows.is_empty()
    }
}

impl ListPatch<InboxLine> {
    /// A held row stays when it equals the new row of its id and comes after the last row that
    /// stayed; every other new row is sent.
    fn between(old: &[InboxLine], new: &[InboxLine]) -> Self {
        let held: HashMap<&str, usize> = old
            .iter()
            .enumerate()
            .map(|(index, row)| (row.id.as_str(), index))
            .collect();
        let mut patch = Self::default();
        // The first held index not yet kept or dropped.
        let mut next = 0;
        for (index, row) in new.iter().enumerate() {
            match held.get(row.id.as_str()) {
                Some(&was) if was >= next && old[was] == *row => {
                    patch.drop.extend(next..was);
                    next = was + 1;
                }
                _ => {
                    patch.at.push(index);
                    patch.rows.push(row.clone());
                }
            }
        }
        patch.drop.extend(next..old.len());
        patch
    }

    fn apply(self, held: &mut Vec<InboxLine>) -> Result<(), PatchError> {
        if self.at.len() != self.rows.len() {
            return Err(PatchError(
                "a list patch names a different number of indexes and rows",
            ));
        }
        let ascends_below = |indexes: &[usize], end: usize| {
            indexes.windows(2).all(|pair| pair[0] < pair[1])
                && indexes.last().is_none_or(|&last| last < end)
        };
        if !ascends_below(&self.drop, held.len()) {
            return Err(PatchError(
                "a list patch drops a row the list does not hold",
            ));
        }
        let len = held.len() - self.drop.len() + self.rows.len();
        if !ascends_below(&self.at, len) {
            return Err(PatchError("a list patch inserts past the end of the list"));
        }
        let old = std::mem::replace(held, Vec::with_capacity(len));
        let mut dropped = self.drop.into_iter().peekable();
        let mut kept = old
            .into_iter()
            .enumerate()
            .filter_map(|(index, row)| dropped.next_if_eq(&index).is_none().then_some(row));
        for (at, row) in self.at.into_iter().zip(self.rows) {
            let before = at - held.len();
            held.extend(kept.by_ref().take(before));
            held.push(row);
        }
        held.extend(kept);
        Ok(())
    }
}

/// The `inbox` section as an edit of the one the subscriber holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxPatch {
    pub open: usize,
    pub urgent: usize,
    #[serde(default, skip_serializing_if = "ListPatch::is_empty")]
    pub items: ListPatch<InboxLine>,
    #[serde(default, skip_serializing_if = "ListPatch::is_empty")]
    pub settled: ListPatch<InboxLine>,
    /// The whole list, sent only when it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replies: Option<Vec<ReplyLine>>,
    /// The whole list, sent only when it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told_mail: Option<Vec<String>>,
}

impl InboxPatch {
    fn between(old: &InboxView, new: &InboxView) -> Self {
        // Names every field, so one added to `InboxView` cannot be left out of the patch.
        let InboxView {
            open,
            urgent,
            items,
            settled,
            replies,
            told_mail,
        } = new;
        InboxPatch {
            open: *open,
            urgent: *urgent,
            items: ListPatch::between(&old.items, items),
            settled: ListPatch::between(&old.settled, settled),
            replies: (old.replies != *replies).then(|| replies.clone()),
            told_mail: (old.told_mail != *told_mail).then(|| told_mail.clone()),
        }
    }

    fn apply(self, held: &mut InboxView) -> Result<(), PatchError> {
        held.open = self.open;
        held.urgent = self.urgent;
        self.items.apply(&mut held.items)?;
        self.settled.apply(&mut held.settled)?;
        if let Some(replies) = self.replies {
            held.replies = replies;
        }
        if let Some(told_mail) = self.told_mail {
            held.told_mail = told_mail;
        }
        Ok(())
    }
}

/// A patch that cannot apply to the document it was sent against. The subscriber's copy of the
/// document is then unreliable, so it ends the subscription rather than keep drawing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatchError(&'static str);

impl std::fmt::Display for PatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for PatchError {}

/// Declares [`PanelPatch`] from the three kinds of section a document has: `required` ones that are
/// always present, `whole` optional ones that a change replaces in full, and `listed` optional
/// ones that a change replaces row by row. `inbox` is its own kind: whole, or row by row for a
/// subscriber that asks.
macro_rules! panel_patch {
    (
        required { $($required:ident: $required_ty:ty),* $(,)? }
        whole { $($whole:ident: $whole_ty:ty),* $(,)? }
        listed { $($listed:ident: $listed_ty:ty),* $(,)? }
    ) => {
        /// What turns one document into the next. Every field is the change to the section of the
        /// same name in [`PanelState`].
        #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct PanelPatch {
            $(
                #[serde(default, skip_serializing_if = "Option::is_none")]
                pub $required: Option<$required_ty>,
            )*
            $(
                #[serde(default, skip_serializing_if = "Change::is_keep")]
                pub $whole: Change<$whole_ty>,
            )*
            $(
                #[serde(default, skip_serializing_if = "Change::is_keep")]
                pub $listed: Change<Rows<$listed_ty>>,
            )*
            #[serde(default, skip_serializing_if = "Change::is_keep")]
            pub inbox: Change<InboxView>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub inbox_rows: Option<InboxPatch>,
        }

        impl PanelPatch {
            /// What turns `old` into `new`. With `inbox_rows`, a changed inbox that both hold
            /// is patched row by row.
            pub fn between(old: &PanelState, new: &PanelState, inbox_rows: bool) -> Self {
                // Names every section, so a section added to `PanelState` and left out of the lists
                // below stops this compiling instead of going missing from every patch.
                let PanelState { $($required: _,)* $($whole: _,)* $($listed: _,)* inbox: _ } = new;
                let (inbox, inbox_rows) = match (&old.inbox, &new.inbox) {
                    (Some(old), Some(new)) if inbox_rows && old != new => {
                        (Change::Keep, Some(InboxPatch::between(old, new)))
                    }
                    _ => (Change::between(&old.inbox, &new.inbox), None),
                };
                Self {
                    inbox,
                    inbox_rows,
                    $( $required: (old.$required != new.$required).then(|| new.$required.clone()), )*
                    $( $whole: Change::between(&old.$whole, &new.$whole), )*
                    $( $listed: Change::listed(&old.$listed, &new.$listed), )*
                }
            }

            /// Turn the document the patch was made against into the one it was made to reach.
            pub fn apply(self, document: &mut PanelState) -> Result<(), PatchError> {
                $( if let Some(value) = self.$required { document.$required = value; } )*
                $(
                    match self.$whole {
                        Change::Keep => {}
                        Change::Clear => document.$whole = None,
                        Change::Set(value) => document.$whole = Some(value),
                    }
                )*
                $(
                    match self.$listed {
                        Change::Keep => {}
                        Change::Clear => document.$listed = None,
                        Change::Set(rows) => {
                            let mut held = document.$listed.take().unwrap_or_default();
                            rows.apply(&mut held)?;
                            document.$listed = Some(held);
                        }
                    }
                )*
                match self.inbox {
                    Change::Keep => {}
                    Change::Clear => document.inbox = None,
                    Change::Set(value) => document.inbox = Some(value),
                }
                if let Some(rows) = self.inbox_rows {
                    let held = document.inbox.as_mut().ok_or(PatchError(
                        "an inbox rows patch meets a document with no inbox",
                    ))?;
                    rows.apply(held)?;
                }
                Ok(())
            }
        }
    };
}

panel_patch! {
    required {
        schema: String,
        harness: HarnessInfo,
        session: SessionState,
        model: ModelInfo,
        panel_clients: usize,
        provider_balances: Vec<ProviderBalance>,
    }
    whole {
        tokens: TokenCounts,
        token_usage: TokenUsage,
        speed: SpeedInfo,
        context: ContextFill,
        todos: Vec<TodoPhaseView>,
        asks: Vec<AskRowView>,
        jobs: Vec<JobInfo>,
        running_jobs: Vec<JobInfo>,
        subagents: Vec<SubagentInfo>,
        settings: Vec<SettingView>,
        hooks: Vec<HookInfo>,
        machine: MachineInfo,
        where_runs: WhereRuns,
        queue: Vec<QueueItemView>,
        mail: MailView,
        activities: Vec<ActivityView>,
        extensions: ExtensionsView,
        rules: Vec<RuleView>,
        usage: UsageInfo,
        plan_limits: Vec<PlanLimit>,
        request_failures: Vec<RequestFailure>,
        detail: DetailInfo,
        models: ModelsInfo,
        providers: Vec<ProviderInfo>,
        devices: Vec<DeviceInfo>,
        build_queue: Vec<BuildTicket>,
        land_heads: Vec<LandHead>,
        gates_queued: u32,
        units: Vec<UnitInfo>,
        irc: Vec<IrcMessage>,
        pool: PoolView,
        gate_receipts: Vec<GateReceipt>,
        proxy: ProxyView,
        fleet: FleetInfo,
        projects: Vec<ProjectInfo>,
    }
    listed {
        lanes: LaneInfo,
        agents: AgentInfo,
        sessions: SessionRowView,
    }
}

impl PanelPatch {
    /// The patch changes nothing: the two documents it was made from were equal.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

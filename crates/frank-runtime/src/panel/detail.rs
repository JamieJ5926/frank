use frank_panel_wire::{DetailInfo, RecordKindCount, TurnCount};

use frank_archive::usage::DetailSnapshot;

/// The `detail` section: absent when the session has no journal entry.
pub(super) fn detail_section(snapshot: &DetailSnapshot) -> Option<DetailInfo> {
    if snapshot.kinds.is_empty() && snapshot.turns.is_empty() {
        return None;
    }
    Some(DetailInfo {
        kinds: snapshot
            .kinds
            .iter()
            .map(|count| RecordKindCount {
                kind: count.kind.name().to_owned(),
                count: count.count,
            })
            .collect(),
        turns: snapshot
            .turns
            .iter()
            .map(|turn| TurnCount {
                turn: turn.turn,
                messages: turn.messages,
                tool_calls: turn.tool_calls,
                tokens_in: turn.tokens_in,
                tokens_out: turn.tokens_out,
                cost_nano_usd: turn.cost_nano_usd,
                ok: turn.ok,
            })
            .collect(),
    })
}

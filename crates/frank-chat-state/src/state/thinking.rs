//! Reasoning token counts: the count a reply's usage reports for its reasoning is stamped on
//! the reply's thinking row so the folded thinking summary can print it.

use super::*;

/// Stamps `tokens` on the last thinking row at or after `from` in `rows`, the row a reply's folded
/// thinking summary shows. `None` stamps nothing, so the row draws no token count.
pub(super) fn stamp_reasoning(rows: &mut Rows, from: usize, tokens: Option<u64>) {
    let Some(tokens) = tokens else {
        return;
    };
    let Some(index) = (from..rows.len())
        .rev()
        .find(|&index| matches!(rows[index], Entry::Thinking { .. }))
    else {
        return;
    };
    if let Entry::Thinking { tokens: slot, .. } = &mut rows[index] {
        *slot = Some(tokens);
    }
    rows.touch(index);
}

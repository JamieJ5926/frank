use frank_panel_wire::{QueueItemView, QueueKind};

/// Steering messages first, then follow-up messages, each in queue order.
pub(super) fn queue_section(
    steering: &[String],
    follow_up: &[String],
) -> Option<Vec<QueueItemView>> {
    let items: Vec<QueueItemView> = steering
        .iter()
        .map(|text| QueueItemView {
            kind: QueueKind::Steering,
            text: text.clone(),
        })
        .chain(follow_up.iter().map(|text| QueueItemView {
            kind: QueueKind::FollowUp,
            text: text.clone(),
        }))
        .collect();
    (!items.is_empty()).then_some(items)
}

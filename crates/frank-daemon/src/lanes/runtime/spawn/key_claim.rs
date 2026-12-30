use super::*;

impl LaneRuntime {
    /// Claim `key` for the spawn about to await a preflight, or the lane a claim already names.
    /// The owner must call [`finish_key`] so a waiter does not sit on a dropped sender.
    pub(super) async fn hold_key(self: &Rc<Self>, key: &str) -> HeldKey {
        loop {
            if let Some(id) = self
                .orch
                .borrow()
                .lane_by_key(key)
                .map(|lane| lane.id.clone())
            {
                return HeldKey::Lane(id);
            }
            let waiting = {
                let mut claims = self.key_claims.borrow_mut();
                if let Some(sender) = claims.get(key) {
                    Some(sender.subscribe())
                } else {
                    let (sender, _) = tokio::sync::watch::channel(None);
                    claims.insert(key.to_owned(), sender);
                    None
                }
            };
            let Some(mut receiver) = waiting else {
                return HeldKey::Owner;
            };
            loop {
                if let Some(id) = receiver.borrow().clone() {
                    return HeldKey::Lane(id);
                }
                if receiver.changed().await.is_err() {
                    break;
                }
            }
        }
    }

    pub(super) fn finish_key(&self, key: &str, lane: Option<&str>) {
        let sender = self.key_claims.borrow_mut().remove(key);
        if let (Some(sender), Some(lane)) = (sender, lane) {
            let _ = sender.send(Some(lane.to_owned()));
        }
    }
}

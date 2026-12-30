//! The session's entries read from one point on, for the Inbox's Replies folder.

use super::*;

impl SessionManager {
    /// The entries after `after` in file order whose kind `wanted` accepts, or every one when `after`
    /// is `None`. `after` is found through `by_id`, so only the slots past it are visited, and a body
    /// is read back only for a wanted kind. An `after` the file does not hold is an error.
    pub fn entries_after(
        &self,
        after: Option<&str>,
        wanted: impl Fn(Kind) -> bool,
    ) -> Result<Vec<Cow<'_, SessionEntry>>> {
        let start = match after {
            Some(id) => match self.by_id.get(id) {
                Some(&index) => index + 1,
                None => bail!("Entry {id} not found"),
            },
            None => 0,
        };
        let mut file = None;
        (start..self.slots.len())
            .filter(|&index| wanted(self.slots[index].head.kind))
            .map(|index| self.body_with(index, &mut file))
            .collect()
    }

    /// The lane of each call entry after `after` in file order, read from its head, so no body is
    /// read. `after` is found the same way as in `entries_after`, and an `after` the file does not
    /// hold is an error.
    pub fn call_lanes_after(&self, after: Option<&str>) -> Result<Vec<&str>> {
        let start = match after {
            Some(id) => match self.by_id.get(id) {
                Some(&index) => index + 1,
                None => bail!("Entry {id} not found"),
            },
            None => 0,
        };
        Ok(self.slots[start..]
            .iter()
            .filter(|slot| slot.head.kind == Kind::Call)
            .filter_map(|slot| slot.head.lane.as_deref())
            .collect())
    }
}

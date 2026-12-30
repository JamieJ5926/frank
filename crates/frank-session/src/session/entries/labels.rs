use super::SessionEntry;
use std::collections::HashMap;

/// Every label a run of entries holds now, by the entry it marks: the newest `label` entry for a
/// target wins, and one with no label removes the target from the map.
pub fn labels(entries: &[SessionEntry]) -> HashMap<String, String> {
    let mut labels = HashMap::new();
    for entry in entries {
        let SessionEntry::Label(entry) = entry else {
            continue;
        };
        match entry
            .label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
        {
            Some(label) => {
                labels.insert(entry.target_id.clone(), label.to_owned());
            }
            None => {
                labels.remove(&entry.target_id);
            }
        }
    }
    labels
}

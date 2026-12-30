//! Which lanes are attempts of the same request: the one rule the web page's agent list, right column and
//! agent detail use, and the chat panel's listing rule (`crate::listed`).

use std::collections::{HashMap, HashSet};

use crate::LaneInfo;

/// The attempts of every request in one feed's lanes.
pub struct Attempts {
    chains: Vec<Vec<String>>,
    by_id: HashMap<String, usize>,
    unclear: HashSet<String>,
}

struct Named<'a> {
    lane: &'a LaneInfo,
    name: &'a str,
    number: u64,
    started: u64,
    settled: Option<u64>,
    /// The lane's recorded revive family: lanes joined by `revived_from`, each alone when no link touches it.
    family: usize,
    /// The earliest start among the family, which decides whether the family followed an earlier lane.
    family_started: u64,
    /// A lane alone in its family takes its successor, or its doubt, from its name; a recorded link wins.
    alone: bool,
    /// A family holding a revive whose origin lane is not listed: never matched by name, as source or candidate.
    orphan: bool,
}

impl Attempts {
    pub fn new(lanes: &[LaneInfo]) -> Self {
        let at: HashMap<&str, usize> = lanes.iter().enumerate().map(|(i, lane)| (lane.id.as_str(), i)).collect();
        let mut root: Vec<usize> = (0..lanes.len()).collect();
        fn find(root: &mut [usize], mut i: usize) -> usize {
            while root[i] != i {
                root[i] = root[root[i]];
                i = root[i];
            }
            i
        }
        for (i, lane) in lanes.iter().enumerate() {
            if let Some(from) = lane.revived_from.as_deref().and_then(|from| at.get(from)) {
                let (a, b) = (find(&mut root, i), find(&mut root, *from));
                if a != b {
                    root[a] = b;
                }
            }
        }
        let family: Vec<usize> = (0..lanes.len()).map(|i| find(&mut root, i)).collect();
        let mut family_size: HashMap<usize, usize> = HashMap::new();
        let mut family_started: HashMap<usize, u64> = HashMap::new();
        for (i, lane) in lanes.iter().enumerate() {
            *family_size.entry(family[i]).or_default() += 1;
            let started = lane.started_ms.unwrap_or_default();
            family_started
                .entry(family[i])
                .and_modify(|first| *first = (*first).min(started))
                .or_insert(started);
        }
        let mut family_orphan: HashSet<usize> = HashSet::new();
        for (i, lane) in lanes.iter().enumerate() {
            if lane.revived_from.as_deref().is_some_and(|from| !at.contains_key(from)) {
                family_orphan.insert(family[i]);
            }
        }

        let mut revivals: HashMap<_, Vec<_>> = HashMap::new();
        for lane in lanes {
            if let Some(from) = lane.revived_from.as_deref() {
                revivals.entry(from).or_default().push(lane.id.as_str());
            }
        }

        let mut next = HashMap::new();
        let mut unclear = HashSet::new();
        let mut groups: HashMap<_, Vec<_>> = HashMap::new();
        for (i, lane) in lanes.iter().enumerate() {
            if let Some(revived) = revivals.get(lane.id.as_str()) {
                if let [id] = revived.as_slice() {
                    next.insert(lane.id.as_str(), *id);
                } else if ended_badly(lane) {
                    unclear.insert(lane.id.clone());
                }
            }
            let Some(session) = lane.session.as_deref().filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(name) = name(lane) else { continue };
            let (base, number) = split(name);
            groups.entry((session, base)).or_default().push(Named {
                lane,
                name,
                number,
                started: lane.started_ms.unwrap_or_default(),
                settled: lane.settled_ms,
                family: family[i],
                family_started: family_started[&family[i]],
                alone: family_size[&family[i]] == 1 && !family_orphan.contains(&family[i]),
                orphan: family_orphan.contains(&family[i]),
            });
        }

        for group in groups.values() {
            if group.len() == 1 {
                continue;
            }
            let mut duplicate = false;
            let mut named: HashMap<&str, usize> = HashMap::new();
            for item in group {
                if let Some(&family) = named.get(item.name) {
                    duplicate |= family != item.family;
                } else {
                    named.insert(item.name, item.family);
                }
            }
            for item in group {
                if !item.alone || !ended_badly(item.lane) {
                    continue;
                }
                let later: Vec<&Named> = group
                    .iter()
                    .filter(|other| {
                        other.family != item.family
                            && !other.orphan
                            && other.family_started > item.started
                            && item.settled.is_none_or(|settled| other.family_started >= settled)
                    })
                    .collect();
                if later.is_empty() {
                    continue;
                }
                if !duplicate && let Some(expected) = item.number.max(1).checked_add(1) {
                    let mut matching: Vec<&Named> =
                        later.iter().copied().filter(|other| other.number == expected).collect();
                    matching.sort_by_key(|other| other.started);
                    let families: HashSet<usize> = matching.iter().map(|other| other.family).collect();
                    if families.len() == 1 {
                        next.insert(item.lane.id.as_str(), matching[0].lane.id.as_str());
                        continue;
                    }
                }
                unclear.insert(item.lane.id.clone());
            }
        }

        let mut counts = HashMap::new();
        for &target in next.values() {
            *counts.entry(target).or_insert(0usize) += 1;
        }
        for lane in lanes {
            let id = lane.id.as_str();
            if next.get(id).is_some_and(|&target| counts[target] > 1) {
                next.remove(id);
                if ended_badly(lane) {
                    unclear.insert(lane.id.clone());
                }
            }
        }

        // With at most one predecessor, a walk cannot enter a cycle from outside.
        let mut visited = HashSet::new();
        let mut walk = HashSet::new();
        let mut cycles: HashSet<&str> = HashSet::new();
        for &start in next.keys() {
            let mut id = start;
            walk.clear();
            for _ in 0..lanes.len() {
                if !visited.insert(id) {
                    break;
                }
                walk.insert(id);
                let Some(&after) = next.get(id) else { break };
                if walk.contains(after) {
                    cycles.extend(walk.drain());
                    break;
                }
                id = after;
            }
        }
        for lane in lanes {
            if cycles.contains(lane.id.as_str()) {
                next.remove(lane.id.as_str());
                if ended_badly(lane) {
                    unclear.insert(lane.id.clone());
                }
            }
        }

        let mut chains = Vec::new();
        let mut by_id = HashMap::new();
        let incoming: HashSet<_> = next.values().copied().collect();
        for lane in lanes {
            if incoming.contains(lane.id.as_str()) {
                continue;
            }
            let mut chain = Vec::new();
            let mut id = lane.id.as_str();
            for _ in 0..lanes.len() {
                by_id.entry(id.to_owned()).or_insert(chains.len());
                chain.push(id.to_owned());
                let Some(&after) = next.get(id) else { break };
                id = after;
            }
            chains.push(chain);
        }
        for lane in lanes {
            if !by_id.contains_key(lane.id.as_str()) {
                by_id.insert(lane.id.clone(), chains.len());
                chains.push(vec![lane.id.clone()]);
            }
        }
        Self {
            chains,
            by_id,
            unclear,
        }
    }

    /// Every attempt of this lane's request, oldest first; just this lane when it stands alone.
    pub fn chain(&self, id: &str) -> &[String] {
        self.by_id.get(id).map_or(&[], |&index| &self.chains[index])
    }

    /// The latest attempt that started after this lane, when the rule is clear.
    pub fn latest(&self, id: &str) -> Option<&str> {
        let last = self.chain(id).last()?.as_str();
        (last != id && !self.unclear.contains(last)).then_some(last)
    }

    /// True when a later attempt probably exists but no link can be shown without guessing.
    pub fn unclear(&self, id: &str) -> bool {
        self.latest(id).is_none() && self.chain(id).iter().any(|member| self.unclear.contains(member))
    }
}

fn ended_badly(lane: &LaneInfo) -> bool {
    matches!(lane.state.as_str(), "failed" | "budget" | "cancelled")
}

/// The name the lane was given, `None` for one that shows only its id.
pub fn name(lane: &LaneInfo) -> Option<&str> {
    lane.display_name
        .as_deref()
        .or(lane.label.as_deref())
        .filter(|name| *name != lane.id)
}

fn split(name: &str) -> (&str, u64) {
    let base = name.trim_end_matches(|c: char| c.is_ascii_digit());
    if base.ends_with(char::is_alphanumeric)
        && let Ok(number) = name[base.len()..].parse()
    {
        return (base, number);
    }
    (name, 0)
}

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use super::git_run;

/// For each queried tip, the queried children it reaches, itself included. One
/// `git rev-list --parents --topo-order` walks every tip, and one reverse pass over its listing folds each
/// parent's bitset into its child, so the ancestry of all lanes costs one process and one pass however many
/// lanes name a parent.
pub(super) struct ReachSets<'a> {
    child_index: HashMap<&'a str, usize>,
    by_tip: HashMap<&'a str, Vec<u64>>,
    words: usize,
}

impl ReachSets<'_> {
    /// Whether `child` is `tip` or an ancestor of `tip` that the `rev-list` graph names. A tip or child absent
    /// from the queried sets reaches nothing.
    pub(super) fn reaches(&self, tip: &str, child: &str) -> bool {
        let Some(&bit) = self.child_index.get(child) else {
            return false;
        };
        let word = bit / 64;
        if word >= self.words {
            return false;
        }
        let Some(bits) = self.by_tip.get(tip) else {
            return false;
        };
        bits.get(word).is_some_and(|bits| bits & (1u64 << (bit % 64)) != 0)
    }
}

/// For each tip, the commits it reaches among `children`, itself included. One
/// `git rev-list --parents --topo-order` walks every tip, so the ancestry of all lanes costs one process however
/// many lanes name a parent.
pub(super) fn reach_sets<'a>(
    repo: &Path,
    tips: &BTreeSet<&'a str>,
    children: &BTreeSet<&'a str>,
) -> anyhow::Result<ReachSets<'a>> {
    let child_index: HashMap<&'a str, usize> = children
        .iter()
        .enumerate()
        .map(|(index, &child)| (child, index))
        .collect();
    let words = children.len().div_ceil(64);
    let mut by_tip: HashMap<&'a str, Vec<u64>> = HashMap::new();
    if tips.is_empty() {
        return Ok(ReachSets { child_index, by_tip, words });
    }
    let input: String = tips.iter().map(|tip| format!("{tip}\n")).collect();
    let (ok, listing) = git_run(
        repo,
        &["rev-list", "--parents", "--topo-order", "--missing=allow-any", "--stdin"],
        &input,
    )?;
    if !ok {
        return Ok(ReachSets { child_index, by_tip, words });
    }
    // Each line is a commit, then its parents. `--topo-order` lists a commit before its parents, so iterating
    // the listing in reverse computes every parent's bitset before the child that folds it in.
    let mut nodes: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut node_index: HashMap<&str, usize> = HashMap::new();
    for line in listing.lines() {
        let mut fields = line.split(' ');
        let Some(sha) = fields.next() else { continue };
        node_index.insert(sha, nodes.len());
        nodes.push((sha, fields.collect()));
    }
    // Row `pos` is `sets[pos * words .. (pos + 1) * words]`.
    let mut sets = vec![0_u64; nodes.len() * words];
    for pos in (0..nodes.len()).rev() {
        let (sha, parents) = &nodes[pos];
        if let Some(&bit) = child_index.get(sha) {
            sets[pos * words + bit / 64] |= 1u64 << (bit % 64);
        }
        for &parent in parents {
            if let Some(&pi) = node_index.get(parent) {
                for w in 0..words {
                    let value = sets[pi * words + w];
                    sets[pos * words + w] |= value;
                }
            } else if let Some(&bit) = child_index.get(parent) {
                // A parent named in a listed line but absent from the listing is still reached, as a leaf: it
                // has no row of its own, so only its own bit can be set.
                sets[pos * words + bit / 64] |= 1u64 << (bit % 64);
            }
        }
    }
    for &tip in tips {
        let bits = match node_index.get(tip) {
            Some(&pos) => sets[pos * words..(pos + 1) * words].to_vec(),
            // A tip absent from the listing reaches only itself.
            None => {
                let mut bits = vec![0_u64; words];
                if let Some(&bit) = child_index.get(tip) {
                    bits[bit / 64] |= 1u64 << (bit % 64);
                }
                bits
            }
        };
        by_tip.insert(tip, bits);
    }
    Ok(ReachSets { child_index, by_tip, words })
}

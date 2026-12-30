//! Port of jsdiff 8.0.4 `diffLines`, used under the BSD-3-Clause licence.
//! Copyright (c) 2009-2015, Kevin Decker <kpdecker@gmail.com>
//! See THIRD_PARTY_NOTICES.md.
//!
//! Line diff ported from jsdiff 8.0.4 `diffLines`: `libesm/diff/base.js` (the Myers walk and
//! `buildValues`) and `libesm/diff/line.js` (the tokenizer). The walk order and tie-breaking pick
//! which repeated lines pair up, so this follows jsdiff's branch order rather than any minimal diff.

/// One run of a single kind, as jsdiff's `diffLines` returns it. Each line keeps its trailing `\n`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Part<'a> {
    pub(super) added: bool,
    pub(super) removed: bool,
    pub(super) lines: Vec<&'a str>,
}

/// jsdiff's linked `Component`, kept in an arena so that paths can share their history.
#[derive(Clone, Copy)]
struct Component {
    count: u32,
    added: bool,
    removed: bool,
    // Arena index plus one: a 4-byte link whose zero value is the `None` niche.
    previous: Option<std::num::NonZeroU32>,
}

/// Stores an arena index in `Component::previous`, as its index plus one. `push` has already
/// checked that every index fits in u32, so the `as u32` cannot truncate.
fn link(index: Option<usize>) -> Option<std::num::NonZeroU32> {
    index.and_then(|index| std::num::NonZeroU32::new(index as u32 + 1))
}

/// jsdiff's `{ oldPos, lastComponent }`.
#[derive(Clone, Copy)]
struct Path {
    old_pos: isize,
    last: Option<usize>,
}

pub(super) fn diff_lines<'a>(old: &'a str, new: &'a str) -> Vec<Part<'a>> {
    Walk {
        old: old.split_inclusive('\n').collect(),
        new: new.split_inclusive('\n').collect(),
        arena: Vec::new(),
    }
    .diff()
}

struct Walk<'a> {
    old: Vec<&'a str>,
    new: Vec<&'a str>,
    arena: Vec<Component>,
}

impl<'a> Walk<'a> {
    fn diff(&mut self) -> Vec<Part<'a>> {
        let old_len = self.old.len() as isize;
        let new_len = self.new.len() as isize;
        let max_edit = old_len + new_len;

        // jsdiff indexes `bestPath` by diagonal, which goes negative; the offset maps the
        // diagonals `-(max_edit + 1)..=max_edit + 1` into one Vec.
        let offset = max_edit + 1;
        let at = |diagonal: isize| (diagonal + offset) as usize;
        let mut best: Vec<Option<Path>> = vec![None; (2 * max_edit + 3) as usize];

        let mut root = Path {
            old_pos: -1,
            last: None,
        };
        let new_pos = self.extract_common(&mut root, 0);
        if root.old_pos + 1 >= old_len && new_pos + 1 >= new_len {
            return self.build_values(root.last);
        }
        best[at(0)] = Some(root);

        let mut min_diagonal = isize::MIN;
        let mut max_diagonal = isize::MAX;
        for edit_length in 1..=max_edit {
            let mut diagonal = (-edit_length).max(min_diagonal);
            while diagonal <= edit_length.min(max_diagonal) {
                let remove_path = best[at(diagonal - 1)].take();
                let add_path = best[at(diagonal + 1)];

                let can_add = add_path.is_some_and(|path| {
                    let new_pos = path.old_pos - diagonal;
                    0 <= new_pos && new_pos < new_len
                });
                let can_remove = remove_path.is_some_and(|path| path.old_pos + 1 < old_len);
                if !can_add && !can_remove {
                    best[at(diagonal)] = None;
                    diagonal += 2;
                    continue;
                }

                let use_add = !can_remove
                    || matches!(
                        (remove_path, add_path),
                        (Some(removed), Some(added)) if can_add && removed.old_pos < added.old_pos
                    );
                let (origin, added, old_pos_step) = if use_add {
                    (add_path, true, 0)
                } else {
                    (remove_path, false, 1)
                };
                let origin = origin.expect("jsdiff only takes a branch whose path exists");
                let mut base = self.add_to_path(origin, added, !added, old_pos_step);

                let new_pos = self.extract_common(&mut base, diagonal);
                if base.old_pos + 1 >= old_len && new_pos + 1 >= new_len {
                    return self.build_values(base.last);
                }
                best[at(diagonal)] = Some(base);
                if base.old_pos + 1 >= old_len {
                    max_diagonal = max_diagonal.min(diagonal - 1);
                }
                if new_pos + 1 >= new_len {
                    min_diagonal = min_diagonal.max(diagonal + 1);
                }
                diagonal += 2;
            }
        }
        unreachable!("jsdiff's maxEditLength (old + new) always reaches both ends")
    }

    fn push(&mut self, component: Component) -> usize {
        self.arena.push(component);
        let len = u32::try_from(self.arena.len()).expect("line diff arena index exceeds u32");
        (len - 1) as usize
    }

    fn add_to_path(&mut self, path: Path, added: bool, removed: bool, old_pos_step: isize) -> Path {
        let component = match path.last.map(|index| self.arena[index]) {
            Some(last) if last.added == added && last.removed == removed => Component {
                count: last.count + 1,
                added,
                removed,
                previous: last.previous,
            },
            _ => Component {
                count: 1,
                added,
                removed,
                previous: link(path.last),
            },
        };
        Path {
            old_pos: path.old_pos + old_pos_step,
            last: Some(self.push(component)),
        }
    }

    /// Follows the diagonal while lines match, returns the new-side position.
    fn extract_common(&mut self, base: &mut Path, diagonal: isize) -> isize {
        let old_len = self.old.len() as isize;
        let new_len = self.new.len() as isize;
        let mut old_pos = base.old_pos;
        let mut new_pos = old_pos - diagonal;
        let mut common = 0;
        while new_pos + 1 >= 0
            && new_pos + 1 < new_len
            && old_pos + 1 < old_len
            && self.old[(old_pos + 1) as usize] == self.new[(new_pos + 1) as usize]
        {
            new_pos += 1;
            old_pos += 1;
            common += 1;
        }
        if common > 0 {
            base.last = Some(self.push(Component {
                count: common,
                added: false,
                removed: false,
                previous: link(base.last),
            }));
        }
        base.old_pos = old_pos;
        new_pos
    }

    fn build_values(&self, last: Option<usize>) -> Vec<Part<'a>> {
        let mut chain = Vec::new();
        let mut cursor = last;
        while let Some(index) = cursor {
            chain.push(self.arena[index]);
            cursor = self.arena[index]
                .previous
                .map(|previous| previous.get() as usize - 1);
        }
        chain.reverse();

        let mut parts = Vec::with_capacity(chain.len());
        let (mut old_pos, mut new_pos) = (0, 0);
        for component in chain {
            let count = component.count as usize;
            if component.removed {
                parts.push(Part {
                    added: false,
                    removed: true,
                    lines: self.old[old_pos..old_pos + count].to_vec(),
                });
                old_pos += count;
            } else {
                parts.push(Part {
                    added: component.added,
                    removed: false,
                    lines: self.new[new_pos..new_pos + count].to_vec(),
                });
                new_pos += count;
                if !component.added {
                    old_pos += count;
                }
            }
        }
        parts
    }
}

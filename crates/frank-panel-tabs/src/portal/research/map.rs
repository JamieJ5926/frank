//! The research map: its `## ` headings, the citations and tag lines under each, and the topic a piece takes from them.

use std::cmp::Reverse;
use std::collections::HashMap;

use super::text::{norm, words};

/// The map's sections and what each one holds.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Map {
    /// The map file's modified time in epoch milliseconds.
    pub modified: u64,
    headings: Vec<String>,
    /// Each heading in `norm` form, for the folder rule.
    normal: Vec<String>,
    /// The headings each word of a heading is in.
    heading_words: HashMap<String, Vec<usize>>,
    /// How many times each word of a `| tags:` line occurs in the map.
    total: HashMap<String, usize>,
    /// How many of those occurrences are under each heading.
    under: HashMap<String, HashMap<usize, usize>>,
    /// Under which heading each cited piece name is cited, and how often.
    cited: HashMap<String, HashMap<usize, usize>>,
}

impl Map {
    /// The sections of the map `text`, read at `modified`.
    pub fn parse(text: &str, modified: u64) -> Map {
        let mut map = Map {
            modified,
            ..Map::default()
        };
        let mut current: Option<usize> = None;
        for line in text.lines() {
            let line = line.trim();
            if let Some(heading) = line.strip_prefix("## ") {
                map.headings.push(heading.trim().to_owned());
                current = Some(map.headings.len() - 1);
                continue;
            }
            let Some(section) = current else {
                continue;
            };
            for name in citations(line) {
                *map.cited
                    .entry(name)
                    .or_default()
                    .entry(section)
                    .or_default() += 1;
            }
            if let Some(tags) = line.strip_prefix("| tags:") {
                for word in words(tags).into_iter().filter(|word| word.len() >= 3) {
                    *map.total.entry(word.clone()).or_default() += 1;
                    *map.under
                        .entry(word)
                        .or_default()
                        .entry(section)
                        .or_default() += 1;
                }
            }
        }
        for (index, heading) in map.headings.iter().enumerate() {
            for word in words(heading) {
                let indexes = map.heading_words.entry(word).or_default();
                if !indexes.contains(&index) {
                    indexes.push(index);
                }
            }
        }
        map.normal = map.headings.iter().map(|heading| norm(heading)).collect();
        map
    }

    /// The topic of a piece: its front matter's topic when that is a heading; else the heading its name is cited under
    /// most; else the heading of its knowledge folder (`folder`, when the piece is a knowledge page) when the folder's
    /// name matches one; else the heading the words of its name point at, when that score is 0.8 or more; else none.
    pub fn topic(&self, name: &str, front: Option<&str>, folder: Option<&str>) -> Option<String> {
        if let Some(front) = front {
            if let Some(index) = self
                .headings
                .iter()
                .position(|heading| heading.as_str() == front)
            {
                return Some(self.headings[index].clone());
            }
        }
        if let Some(cited) = self.cited.get(name) {
            let best = cited
                .iter()
                .max_by_key(|entry| (*entry.1, Reverse(*entry.0)))
                .map(|entry| *entry.0);
            if let Some(index) = best {
                return Some(self.headings[index].clone());
            }
        }
        if let Some(folder) = folder {
            let folder = norm(folder);
            if let Some(index) = self.normal.iter().position(|heading| *heading == folder) {
                return Some(self.headings[index].clone());
            }
        }
        self.topic_of_text(name)
    }

    /// The heading the words of `text` point at, by the map's word score, when that score is 0.8 or more.
    pub fn topic_of_text(&self, text: &str) -> Option<String> {
        let mut names: Vec<String> = words(text)
            .into_iter()
            .filter(|word| word.len() >= 3)
            .collect();
        names.sort();
        names.dedup();
        let mut score: HashMap<usize, f64> = HashMap::new();
        for word in &names {
            let total = self.total.get(word).copied().unwrap_or(0);
            if total >= 3 {
                let weight = (total as f64).log10().min(1.0);
                for (&index, &count) in self.under.get(word).into_iter().flatten() {
                    *score.entry(index).or_default() +=
                        (count as f64 / total as f64).powf(1.5) * weight;
                }
            }
            for &index in self.heading_words.get(word).into_iter().flatten() {
                *score.entry(index).or_default() += 0.7;
            }
        }
        let (index, value) = score
            .into_iter()
            .max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0)))?;
        (value >= 0.8).then(|| self.headings[index].clone())
    }
}

/// The piece names a line cites: the word after `Research/` and after `report: `, up to a space or punctuation.
fn citations(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    for marker in ["Research/", "report: "] {
        let mut rest = line;
        while let Some(at) = rest.find(marker) {
            let after = &rest[at + marker.len()..];
            let end = after
                .find(|c: char| c.is_whitespace() || ")]`,|*\"'<>;".contains(c))
                .unwrap_or(after.len());
            let name = after[..end].trim_end_matches(['.', ':']);
            if !name.is_empty() {
                found.push(name.to_owned());
            }
            rest = &after[end..];
        }
    }
    found
}

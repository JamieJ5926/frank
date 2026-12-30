//! The frontmatter of one knowledge-base file: `add` writes it, `search` reads it back.

use serde::{Deserialize, Serialize};

use super::SourceRec;

#[derive(Debug, Deserialize)]
pub struct Frontmatter {
    pub id: String,
    pub topic: String,
    pub claim: String,
    pub confidence: String,
    #[serde(default)]
    pub sources: Vec<SourceRec>,
    #[serde(default)]
    pub recheck_by: String,
    #[serde(default)]
    pub supersedes: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub author: String,
    pub retrieved_at: String,
}

/// The file text: the frontmatter, one `key: value` per line in the contract's key order, then the
/// evidence as the body. Strings and lists are JSON, so a value holding a quote or a newline stays
/// on its line.
pub fn to_text(fm: &Frontmatter, evidence: &str) -> String {
    fn json<T: Serialize + ?Sized>(value: &T) -> String {
        serde_json::to_string(value).expect("strings and lists of plain data serialize")
    }
    format!(
        "---\nid: {}\ntopic: {}\nclaim: {}\nconfidence: {}\nsources: {}\nrecheck_by: {}\n\
         supersedes: {}\ntags: {}\nauthor: {}\nretrieved_at: {}\n---\n{}\n",
        json(&fm.id),
        json(&fm.topic),
        json(&fm.claim),
        json(&fm.confidence),
        json(&fm.sources),
        json(&fm.recheck_by),
        json(&fm.supersedes),
        json(&fm.tags),
        json(&fm.author),
        json(&fm.retrieved_at),
        evidence.trim_end(),
    )
}

/// The frontmatter of a file that opens with one, or `None` for a file that is not an entry.
pub fn parse(text: &str) -> Option<Frontmatter> {
    let rest = text.strip_prefix("---\n")?;
    let (front, _) = rest.split_once("\n---")?;
    let mut fields = serde_json::Map::new();
    for line in front.lines() {
        let (key, value) = line.split_once(": ")?;
        fields.insert(key.to_owned(), serde_json::from_str(value).ok()?);
    }
    serde_json::from_value(serde_json::Value::Object(fields)).ok()
}

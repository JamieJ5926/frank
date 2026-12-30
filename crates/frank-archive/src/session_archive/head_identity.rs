//! The one rule for "these two shas name the same commit": ignoring case, the shorter sha is a prefix of the longer
//! one and is at least seven characters long. Each macro expands to an SQL fragment, so a `const` query can hold it;
//! `names_same_commit` is the same rule for two shas already in Rust.

/// The seven characters two shas of one commit always share, lower case. A query that needs an indexable first
/// step matches a stored column of this value, or narrows with [`sha_key_range`].
macro_rules! sha_key {
    ($sha:literal) => {
        concat!("substr(lower(", $sha, "), 1, 7)")
    };
}

/// An index range on the lower-case sha column `col` holding every sha that can name the commit of `of`
/// ('g' sorts after every hex digit). `same_commit` still decides.
macro_rules! sha_key_range {
    ($col:literal, $of:literal) => {
        concat!(
            $col,
            " >= ",
            $crate::session_archive::head_identity::sha_key!($of),
            " AND ",
            $col,
            " < ",
            $crate::session_archive::head_identity::sha_key!($of),
            " || 'g'"
        )
    };
}

/// Whether the SQL expressions `a` and `b` name one commit. A NULL sha names none.
macro_rules! same_commit {
    ($a:literal, $b:literal) => {
        concat!(
            "(",
            $crate::session_archive::head_identity::sha_key!($a),
            " = ",
            $crate::session_archive::head_identity::sha_key!($b),
            " AND min(length(",
            $a,
            "), length(",
            $b,
            ")) >= 7",
            " AND substr(lower(",
            $a,
            "), 1, length(",
            $b,
            ")) = substr(lower(",
            $b,
            "), 1, length(",
            $a,
            ")))"
        )
    };
}

pub(super) use {same_commit, sha_key, sha_key_range};

/// `same_commit!` on two strings.
pub(super) fn names_same_commit(a: &str, b: &str) -> bool {
    let shorter = a.len().min(b.len());
    shorter >= 7 && a.as_bytes()[..shorter].eq_ignore_ascii_case(&b.as_bytes()[..shorter])
}

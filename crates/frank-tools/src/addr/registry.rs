//! The address schemes `read` answers, in the order the table lists them. Each scheme file owns
//! its `SchemeEntry`; this table only names them, so `addr.rs` dispatches without knowing a
//! scheme's domain.

use super::{SchemeEntry, artifact, docs, local, proc, xd};

pub static SCHEMES: &[&SchemeEntry] = &[
    &local::ENTRY,
    &artifact::ENTRY,
    &xd::ENTRY,
    &proc::ENTRY,
    &docs::ENTRY,
];

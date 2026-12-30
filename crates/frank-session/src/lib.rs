//! The session store and what it is built from: the JSONL session tree, its entries, compaction,
//! branch summaries, handoff notes, the HTML export, the share upload and the run record.

pub mod export_html;
pub mod run_record;
pub mod session;
pub mod share;

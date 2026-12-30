//! Session persistence: the append-only JSONL tree `SessionManager` owns.
//!
//! Source: pi `packages/coding-agent/src/core/session-manager.ts@746d995`.

pub mod ask;
pub mod branch_summary;
pub mod compaction;
pub mod compaction_notice;
pub mod entries;
pub mod export;
pub mod fork;
pub mod goal;
pub mod handoff_note;
pub mod import;
pub mod intake;
pub mod prewalk;
pub mod prune;
pub mod lane_report;
mod listing;
pub mod receipt;
pub mod rewind;
pub mod store;
pub mod store_caps;
pub mod todo;
pub mod transcript_offload;

pub use compaction::assistant_text;
pub use entries::{
    CURRENT_SESSION_VERSION, ChildComposition, CompactionEntry, CompactionMethod, GoalEntry,
    LabelEntry, ModelChangeEntry, ModelSource, ProfileRecord, SessionEntry, SessionHeader,
    SessionInfo, SessionKind, SessionMessageEntry, ThinkingLevelChangeEntry, UnknownEntry, labels,
};
pub use export::text_transcript;
pub use fork::{ForkAt, ForkCopyGuard, fork_at_keep_lane};
pub use lane_report::{
    delivered_report, delivered_report_since, ends_with_verdict, is_resubmit_note, row_report,
    shown_report,
};
pub use listing::SessionListing;
pub use receipt::{PartKind, PromptReceipt, ReceiptPart, ReceiptVerdict, compare, receipt};
pub use rewind::RewindOutcome;
pub use store::{
    MigrationReport, SessionContext, SessionManager, SessionModel, Tombstone, classify,
    Redacted, default_session_dir, delete_session_files, is_session_file_name, linked_session_dirs,
    migrate_legacy_sessions, redact_message_text, sanitize_session_name, sanitize_session_title,
    session_body_bytes_read, session_dirs, Revision, SessionReader, PrunedResult, ReducedReply,
    apply_tool_result_prunes,
};

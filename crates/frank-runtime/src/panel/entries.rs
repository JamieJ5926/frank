//! The section builders `snapshot` assembles, one per tab that has a panel section.

pub(super) use super::detail::detail_section;
pub(super) use super::hooks::hooks_section;
pub(super) use super::models::models_section;
pub(super) use super::queue::queue_section;
pub(super) use super::session::{speed, token_counts};
pub(super) use super::sessions::sessions_section;
pub(super) use super::usage::usage_section;

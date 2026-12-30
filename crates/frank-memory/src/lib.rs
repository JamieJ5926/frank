//! The optional memory pack: the cross-session memory store and its `/memory` command, the knowledge
//! base and its search, the curation of the skill and hook registries, and the tools an agent calls
//! for memory, the knowledge base and earlier sessions. The prompt texts the memory
//! module reads are passed in as `memory::MemoryTexts`; the host loads them.

pub mod curation;
pub mod kb;
pub mod memory;
pub mod tools;

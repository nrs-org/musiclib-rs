//! Import pipeline: the structured-concurrency traversal that turns URLs into a
//! populated music DB, plus its dedup and progress helpers. Shared by the
//! `import` and `dedup` binaries.

mod album_load;
mod album_match;
pub mod artist_links;
pub mod dedup;
pub mod description_credits;
pub mod embedding;
mod embedding_gpu;
#[cfg(feature = "ffi")]
pub(crate) mod ffi;
pub mod flush;
pub mod importer;
pub mod ingest;
mod merge_guard;
pub mod page_rules;
pub mod pair_facts;
pub mod progress;
pub mod promote;
pub(crate) mod script_file;
pub mod softmatch;
pub mod state;
pub mod topic_import;
pub mod update;

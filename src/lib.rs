//! SegmentLex is a small, dependency-free full-text index used to exercise
//! the correctness boundaries of immutable segments, snapshots, positional
//! queries, scoring and compaction.

pub mod analysis;
pub mod catalog;
pub mod ingest;
pub mod merge;
pub mod model;
pub mod postings;
pub mod query;
pub mod scoring;
pub mod verify;

pub use catalog::{Catalog, CatalogError, FaultPoint, Snapshot, TermStat};
pub use ingest::{DocumentBatch, IndexWriter, UpsertBatch};
pub use model::{Document, Field, Generation, SearchHit};
pub use query::{Expr, QueryParser, SearchOptions};

/// Convenience re-export of the stable-key mixed-batch commit entry points.
pub mod update {
    pub use crate::catalog::Catalog;
    pub use crate::ingest::{DocumentBatch, IndexWriter, UpsertBatch};
}

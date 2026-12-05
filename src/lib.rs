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

pub use catalog::{Catalog, CatalogError, FaultPoint, Snapshot};
pub use ingest::{DocumentBatch, IndexWriter};
pub use model::{Document, Field, Generation, SearchHit};
pub use query::execute_profiled;
pub use query::{Expr, QueryParser, SearchOptions, SearchProfile};
pub use scoring::{Bm25, CorpusStats};

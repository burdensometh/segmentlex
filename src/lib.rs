//! SegmentLex is a small, dependency-free full-text index used to exercise
//! the correctness boundaries of immutable segments, snapshots, positional
//! queries, scoring and compaction.

pub mod analysis;
pub mod catalog;
pub mod cursor;
pub mod ingest;
pub mod merge;
pub mod model;
pub mod postings;
pub mod query;
pub mod scoring;
pub mod verify;

pub use catalog::{Catalog, CatalogError, FaultPoint, Snapshot};
pub use cursor::{Cursor, CursorConfig, CursorError, CursorPage, CursorResult, SearchCursor};
pub use ingest::{DocumentBatch, IndexWriter};
pub use model::{Document, Field, Generation, SearchHit};
pub use query::{Expr, QueryParser, SearchOptions};

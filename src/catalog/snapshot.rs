use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use super::{Catalog, Manifest, State, release_lease};
use crate::cursor::{CursorConfig, CursorError, SearchCursor};
use crate::model::SearchHit;
use crate::model::{Generation, StoredDocument};
use crate::postings::{Segment, SegmentId};
use crate::query::{self, Expr, SearchOptions};

pub struct Snapshot {
    owner: Arc<RwLock<State>>,
    generation: Generation,
    manifest: Manifest,
    segments: BTreeMap<SegmentId, Arc<Segment>>,
}

impl Snapshot {
    pub(super) fn new(
        owner: Arc<RwLock<State>>,
        generation: Generation,
        manifest: Manifest,
        segments: BTreeMap<SegmentId, Arc<Segment>>,
    ) -> Self {
        Self {
            owner,
            generation,
            manifest,
            segments,
        }
    }
    pub fn generation(&self) -> Generation {
        self.generation
    }
    pub fn segment_count(&self) -> usize {
        self.manifest.segments.len()
    }
    pub fn deleted_keys(&self) -> &BTreeSet<String> {
        &self.manifest.deleted
    }
    pub fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.manifest
            .segments
            .iter()
            .filter_map(|m| self.segments.get(&m.id).map(AsRef::as_ref))
    }
    pub fn is_live(&self, key: &str) -> bool {
        !self.manifest.deleted.contains(key)
    }
    pub fn live_documents(&self) -> impl Iterator<Item = (&Segment, u32, &StoredDocument)> {
        self.segments().flat_map(move |segment| {
            segment
                .docs
                .iter()
                .enumerate()
                .filter(move |(_, doc)| self.is_live(&doc.key))
                .map(move |(i, doc)| (segment, i as u32, doc))
        })
    }
    pub fn search(&self, expr: &Expr, options: &SearchOptions) -> Vec<SearchHit> {
        query::execute(self, expr, options)
    }
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Opens a resumable batched cursor pinned to this snapshot's fixed
    /// generation. The cursor's signed token and durable lease carry the same
    /// guarantees as [`Catalog::create_search_cursor`]; paging never observes
    /// later catalog publishes.
    pub fn search_cursor(
        &self,
        expr: &Expr,
        options: &SearchOptions,
        config: CursorConfig,
    ) -> Result<SearchCursor, CursorError> {
        let catalog = Catalog::from_inner(self.owner.clone());
        catalog.create_search_cursor_at(self.generation, expr, options, config)
    }

    /// Convenience cursor factory whose batch size is [`SearchOptions::limit`]
    /// (defaulting to the library default when `limit == 0`).
    pub fn cursor(
        &self,
        expr: &Expr,
        options: &SearchOptions,
    ) -> Result<SearchCursor, CursorError> {
        let page_size = if options.limit == 0 {
            crate::cursor::DEFAULT_PAGE_SIZE
        } else {
            options.limit
        };
        let config = CursorConfig::new(page_size, crate::cursor::DEFAULT_TTL)?;
        self.search_cursor(expr, options, config)
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        release_lease(&self.owner, self.generation);
    }
}

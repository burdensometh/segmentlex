use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use super::{Manifest, State, release_lease};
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
    pub fn segment(&self, id: SegmentId) -> Option<&Segment> {
        self.segments.get(&id).map(AsRef::as_ref)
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
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        release_lease(&self.owner, self.generation);
    }
}

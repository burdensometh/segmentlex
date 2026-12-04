use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use super::{Manifest, State, release_lease};
use crate::model::SearchHit;
use crate::model::{Generation, StoredDocument};
use crate::postings::{Segment, SegmentId};
use crate::query::{self, Expr, SearchOptions};

/// Word-frequency statistics for one `(field, term)` pair in the snapshot's
/// visible complete versions only.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TermStat {
    pub field: String,
    pub term: String,
    /// Total token occurrences across all visible documents.
    pub total_frequency: u64,
    /// Number of distinct visible documents containing the term.
    pub document_frequency: usize,
}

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
    /// Key-level liveness: the key has not been removed by an explicit delete
    /// in this generation. A replaced key stays live because its new complete
    /// version is published under the same stable key.
    pub fn is_live(&self, key: &str) -> bool {
        !self.manifest.deleted.contains(key)
    }
    /// Occurrence-aware visibility. A document occurrence stored in
    /// `segment_id` is visible only when its key was not deleted and this exact
    /// occurrence was not superseded by a replacement batch. The new
    /// generation therefore exposes exactly one complete version per key,
    /// while snapshots from earlier generations keep their own marker set.
    pub fn occurrence_visible(&self, segment_id: SegmentId, key: &str) -> bool {
        !self.manifest.deleted.contains(key)
            && !self
                .manifest
                .superseded
                .contains(&(segment_id, key.to_owned()))
    }
    /// The stable keys with exactly one visible complete version in this
    /// snapshot, sorted.
    pub fn visible_keys(&self) -> BTreeSet<String> {
        self.live_documents()
            .map(|(_, _, doc)| doc.key.clone())
            .collect()
    }
    pub fn live_documents(&self) -> impl Iterator<Item = (&Segment, u32, &StoredDocument)> {
        self.segments().flat_map(move |segment| {
            segment
                .docs
                .iter()
                .enumerate()
                .filter(move |(_, doc)| self.occurrence_visible(segment.id, &doc.key))
                .map(move |(i, doc)| (segment, i as u32, doc))
        })
    }
    /// Aggregate word frequencies over the visible complete versions. Every
    /// read path (search scores, `matched_terms`, highlights and this table)
    /// is therefore backed by the same winning version after a replacement.
    pub fn term_stats(&self) -> BTreeMap<(String, String), TermStat> {
        let mut stats: BTreeMap<(String, String), TermStat> = BTreeMap::new();
        for segment in self.segments() {
            for (key, postings) in &segment.postings {
                for posting in postings {
                    let Some(doc) = segment.document(posting.doc) else {
                        continue;
                    };
                    if !self.occurrence_visible(segment.id, &doc.key) {
                        continue;
                    }
                    let entry = stats
                        .entry((key.field.clone(), key.term.clone()))
                        .or_insert_with(|| TermStat {
                            field: key.field.clone(),
                            term: key.term.clone(),
                            ..TermStat::default()
                        });
                    entry.total_frequency = entry
                        .total_frequency
                        .saturating_add(posting.frequency() as u64);
                    entry.document_frequency += 1;
                }
            }
        }
        stats
    }
    /// Total token frequency of `term` in `field` (or all fields when `None`)
    /// across visible documents.
    pub fn term_frequency(&self, field: Option<&str>, term: &str) -> u64 {
        self.term_stats()
            .iter()
            .filter(|((f, t), _)| t == term && field.map(|wanted| wanted == f).unwrap_or(true))
            .map(|(_, stat)| stat.total_frequency)
            .sum()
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

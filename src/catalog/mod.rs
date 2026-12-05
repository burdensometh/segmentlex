mod manifest;
mod snapshot;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::analysis::Analyzer;
use crate::model::{Document, Generation};
use crate::postings::codec::{read_segment, write_segment};
use crate::postings::{Segment, SegmentId};
pub use manifest::{Manifest, SegmentMeta};
pub use snapshot::Snapshot;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultPoint {
    None,
    AfterSegmentSync,
    BeforeManifestRename,
    AfterManifestRename,
}

#[derive(Debug)]
pub enum CatalogError {
    Io(io::Error),
    Invalid(String),
    Conflict(String),
    Injected(FaultPoint),
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Invalid(e) => write!(f, "invalid index: {e}"),
            Self::Conflict(e) => write!(f, "write conflict: {e}"),
            Self::Injected(point) => write!(f, "injected failure at {point:?}"),
        }
    }
}

impl std::error::Error for CatalogError {}
impl From<io::Error> for CatalogError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

#[derive(Clone)]
pub struct Catalog {
    inner: Arc<RwLock<State>>,
}

#[derive(Debug)]
pub(super) struct State {
    root: PathBuf,
    manifest: Manifest,
    segments: BTreeMap<SegmentId, Arc<Segment>>,
    leases: BTreeMap<Generation, usize>,
    /// Next id handed to a writer. May run ahead of the published manifest
    /// because segment files are written before their manifest enters service.
    reserved_next_segment_id: SegmentId,
    /// Writers currently staging a segment outside the catalog lock.
    pending_writes: usize,
}

/// A segment id reserved for an unpublished output. Holding this guard keeps
/// garbage collection from racing the on-disk write. Dropping it without
/// publishing leaves an id gap and an orphan file, which collection may
/// reclaim later.
pub(crate) struct SegmentReservation {
    catalog: Catalog,
    id: SegmentId,
}

impl SegmentReservation {
    pub(crate) fn id(&self) -> SegmentId {
        self.id
    }
}

impl Drop for SegmentReservation {
    fn drop(&mut self) {
        let mut state = self.catalog.inner.write().unwrap();
        state.pending_writes = state.pending_writes.saturating_sub(1);
    }
}

impl Catalog {
    pub fn create(root: impl AsRef<Path>) -> Result<Self, CatalogError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("segments"))?;
        fs::create_dir_all(root.join("manifests"))?;
        let manifest = Manifest::empty();
        manifest::write_current(&root, &manifest)?;
        Self::open(root)
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self, CatalogError> {
        let root = root.as_ref().to_path_buf();
        let mut manifest = manifest::read_current(&root)?;
        let mut segments = BTreeMap::new();
        for meta in &mut manifest.segments {
            let path = root.join("segments").join(&meta.file);
            let segment = read_segment(&path)?;
            if segment.id != meta.id || segment.docs.len() as u32 != meta.docs {
                return Err(CatalogError::Invalid(format!(
                    "segment {} metadata differs from file",
                    meta.id
                )));
            }
            if meta.bytes == 0 {
                meta.bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            }
            segments.insert(meta.id, Arc::new(segment));
        }
        let reserved_next_segment_id = manifest.next_segment_id;
        Ok(Self {
            inner: Arc::new(RwLock::new(State {
                root,
                manifest,
                segments,
                leases: BTreeMap::new(),
                reserved_next_segment_id,
                pending_writes: 0,
            })),
        })
    }

    pub fn root(&self) -> PathBuf {
        self.inner.read().unwrap().root.clone()
    }
    pub fn generation(&self) -> Generation {
        self.inner.read().unwrap().manifest.generation
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut state = self.inner.write().unwrap();
        let generation = state.manifest.generation;
        *state.leases.entry(generation).or_default() += 1;
        Snapshot::new(
            self.inner.clone(),
            generation,
            state.manifest.clone(),
            state.segments.clone(),
        )
    }

    pub fn add_documents(&self, docs: Vec<Document>) -> Result<Generation, CatalogError> {
        self.add_documents_with_fault(docs, FaultPoint::None)
    }

    pub fn add_documents_with_fault(
        &self,
        docs: Vec<Document>,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        if docs.is_empty() {
            return Err(CatalogError::Invalid("empty document batch".into()));
        }
        {
            let state = self.inner.read().unwrap();
            validate_new_keys(&state.manifest, &state.segments, &docs)?;
        }
        let reservation = self.reserve_segment_id();
        let id = reservation.id();
        let segment = Segment::build(id, docs, &Analyzer::v2()).map_err(CatalogError::Invalid)?;
        let prepared = self.write_segment_file(&segment)?;
        self.publish_new_segment(prepared, fault)
    }

    pub fn delete_keys<I, S>(&self, keys: I) -> Result<Generation, CatalogError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let requested: BTreeSet<String> = keys.into_iter().map(Into::into).collect();
        if requested.is_empty() {
            return Err(CatalogError::Invalid("no document keys supplied".into()));
        }
        let mut state = self.inner.write().unwrap();
        let live = live_keys(&state.manifest, &state.segments);
        let missing: Vec<_> = requested.difference(&live).cloned().collect();
        if !missing.is_empty() {
            return Err(CatalogError::Invalid(format!(
                "keys are not live: {}",
                missing.join(",")
            )));
        }
        let mut next = state.manifest.clone();
        next.generation += 1;
        next.deleted.extend(requested);
        self.publish_locked(&mut state, next, None, FaultPoint::None)
    }

    /// Reserve an id without holding the catalog lock while the segment file is
    /// written. Concurrent writers never collide, and the published manifest
    /// records the reservation high-water mark.
    pub(crate) fn reserve_segment_id(&self) -> SegmentReservation {
        let mut state = self.inner.write().unwrap();
        let id = state.reserved_next_segment_id;
        state.reserved_next_segment_id += 1;
        state.pending_writes += 1;
        drop(state);
        SegmentReservation {
            catalog: self.clone(),
            id,
        }
    }

    /// Write and fsync a fully built segment. This performs no manifest
    /// mutation, so readers keep using the previous generation throughout.
    pub(crate) fn write_segment_file(
        &self,
        segment: &Segment,
    ) -> Result<PreparedSegment, CatalogError> {
        let root = self.root();
        let file = segment_file(segment.id);
        let path = root.join("segments").join(&file);
        write_segment(&path, segment)?;
        sync_directory(&root.join("segments"))?;
        let bytes = fs::metadata(&path)?.len();
        Ok(PreparedSegment {
            segment: segment.clone(),
            file,
            bytes,
        })
    }

    /// Publish exactly one freshly written segment as a new generation.
    fn publish_new_segment(
        &self,
        prepared: PreparedSegment,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        if fault == FaultPoint::AfterSegmentSync {
            return Err(CatalogError::Injected(fault));
        }
        let mut state = self.inner.write().unwrap();
        let keys: Vec<&str> = prepared
            .segment
            .docs
            .iter()
            .map(|doc| doc.key.as_str())
            .collect();
        ensure_keys_available(&state.manifest, &state.segments, &keys)?;
        let mut next = state.manifest.clone();
        next.generation += 1;
        next.next_segment_id = next.next_segment_id.max(state.reserved_next_segment_id);
        let meta = prepared.meta(0);
        next.segments.push(meta);
        self.publish_locked(&mut state, next, Some(prepared.segment), fault)
    }

    /// Publish the output of one merge atomically: the new segment enters the
    /// manifest and the retired inputs leave it in the same atomic pointer
    /// swap. Inputs are never mutated, so snapshots created before the swap
    /// can keep reading their original files.
    ///
    /// The current manifest is re-read under the write lock rather than assumed
    /// to equal the plan's base generation, so segments and deletions committed
    /// while the rewrite ran are preserved. Only the plan's own inputs move out
    /// of the active set; every other change is carried forward.
    pub(crate) fn publish_merged(
        &self,
        prepared: Option<PreparedSegment>,
        output_level: u16,
        retired: &BTreeSet<SegmentId>,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        if fault == FaultPoint::AfterSegmentSync {
            return Err(CatalogError::Injected(fault));
        }
        let mut state = self.inner.write().unwrap();
        let active: BTreeSet<_> = state.manifest.segments.iter().map(|m| m.id).collect();
        if !retired.is_subset(&active) {
            return Err(CatalogError::Conflict(
                "merge input segment is no longer active".into(),
            ));
        }
        let mut next = state.manifest.clone();
        next.generation += 1;
        next.next_segment_id = next.next_segment_id.max(state.reserved_next_segment_id);
        next.segments.retain(|meta| !retired.contains(&meta.id));
        let new_segment = match prepared {
            Some(prepared) => {
                next.segments.push(prepared.meta(output_level));
                Some(prepared.segment)
            }
            None => None,
        };
        self.publish_locked(&mut state, next, new_segment, fault)
    }

    /// Advance the level of one published segment without rewriting it. Used when
    /// a segment already crosses the next tier's size threshold, so promoting it
    /// costs no I/O beyond the manifest.
    pub(crate) fn publish_promoted(
        &self,
        id: SegmentId,
        level: u16,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        let mut state = self.inner.write().unwrap();
        let mut next = state.manifest.clone();
        let Some(meta) = next.segments.iter_mut().find(|m| m.id == id) else {
            return Err(CatalogError::Conflict(
                "promotion target is no longer active".into(),
            ));
        };
        meta.level = level;
        next.generation += 1;
        self.publish_locked(&mut state, next, None, fault)
    }

    fn publish_locked(
        &self,
        state: &mut State,
        next: Manifest,
        new_segment: Option<Segment>,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        if fault == FaultPoint::BeforeManifestRename {
            return Err(CatalogError::Injected(fault));
        }
        manifest::write_current(&state.root, &next)?;
        if let Some(segment) = new_segment {
            state.segments.insert(segment.id, Arc::new(segment));
        }
        state.manifest = next;
        if fault == FaultPoint::AfterManifestRename {
            return Err(CatalogError::Injected(fault));
        }
        Ok(state.manifest.generation)
    }

    /// Remove segment files that are neither live nor referenced by a leased
    /// snapshot. Collection refuses to run while any snapshot lease or in-flight
    /// segment write exists, which also protects files an unpublished writer is
    /// about to attach.
    pub fn collect_garbage(&self) -> Result<Vec<PathBuf>, CatalogError> {
        let state = self.inner.read().unwrap();
        if !state.leases.is_empty() || state.pending_writes > 0 {
            return Ok(Vec::new());
        }
        let active: BTreeSet<_> = state
            .manifest
            .segments
            .iter()
            .map(|m| m.file.as_str())
            .collect();
        let mut removed = Vec::new();
        for entry in fs::read_dir(state.root.join("segments"))? {
            let path = entry?.path();
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.ends_with(".slx") && !active.contains(name) {
                fs::remove_file(&path)?;
                removed.push(path);
            }
        }
        Ok(removed)
    }
}

pub(crate) struct PreparedSegment {
    segment: Segment,
    file: String,
    bytes: u64,
}

impl PreparedSegment {
    pub(crate) fn id(&self) -> SegmentId {
        self.segment.id
    }

    /// Number of live documents the prepared output carries.
    pub(crate) fn documents(&self) -> usize {
        self.segment.docs.len()
    }

    fn meta(&self, level: u16) -> SegmentMeta {
        SegmentMeta {
            id: self.segment.id,
            file: self.file.clone(),
            docs: self.segment.docs.len() as u32,
            format_version: self.segment.format_version,
            bytes: self.bytes,
            level,
        }
    }
}

fn segment_file(id: SegmentId) -> String {
    format!("seg-{id:020}.slx")
}

fn validate_new_keys(
    manifest: &Manifest,
    segments: &BTreeMap<SegmentId, Arc<Segment>>,
    docs: &[Document],
) -> Result<(), CatalogError> {
    let keys: Vec<&str> = docs.iter().map(|doc| doc.key.as_str()).collect();
    ensure_keys_available(manifest, segments, &keys)
}

fn ensure_keys_available(
    manifest: &Manifest,
    segments: &BTreeMap<SegmentId, Arc<Segment>>,
    keys: &[&str],
) -> Result<(), CatalogError> {
    let live = live_keys(manifest, segments);
    let mut batch_keys = BTreeSet::new();
    for key in keys {
        if live.contains(*key) {
            return Err(CatalogError::Conflict(format!(
                "document key already live: {key}"
            )));
        }
        if !batch_keys.insert(*key) {
            return Err(CatalogError::Conflict(format!(
                "duplicate key in batch: {key}"
            )));
        }
    }
    Ok(())
}

fn live_keys(
    manifest: &Manifest,
    segments: &BTreeMap<SegmentId, Arc<Segment>>,
) -> BTreeSet<String> {
    manifest
        .segments
        .iter()
        .flat_map(|meta| {
            segments
                .get(&meta.id)
                .into_iter()
                .flat_map(|s| s.docs.iter())
        })
        .filter(|doc| !manifest.deleted.contains(&doc.key))
        .map(|doc| doc.key.clone())
        .collect()
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

pub(super) fn release_lease(state: &Arc<RwLock<State>>, generation: Generation) {
    let mut state = state.write().unwrap();
    if let Some(count) = state.leases.get_mut(&generation) {
        *count -= 1;
        if *count == 0 {
            state.leases.remove(&generation);
        }
    }
}

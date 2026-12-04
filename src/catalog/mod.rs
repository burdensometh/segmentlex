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
pub use snapshot::{Snapshot, TermStat};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultPoint {
    None,
    AfterSegmentSync,
    BeforeManifestRename,
    AfterManifestRename,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CommitMode {
    /// Baseline add-only semantics: existing visible keys are rejected.
    AddOnly,
    /// Stable-key upsert: inserts and replacements mix freely in one batch.
    Upsert,
}

/// Whole-batch validation that runs before any segment is built or written.
/// Any failure rejects the entire batch so generation and segment number do
/// not move. Mirrors the per-document invariants enforced by `Segment::build`.
fn validate_batch(docs: &[Document]) -> Result<(), CatalogError> {
    if docs.is_empty() {
        return Err(CatalogError::Invalid("empty document batch".into()));
    }
    let mut batch_keys = BTreeSet::new();
    for doc in docs {
        if doc.key.trim().is_empty() {
            return Err(CatalogError::Invalid("document key cannot be empty".into()));
        }
        if !batch_keys.insert(doc.key.clone()) {
            return Err(CatalogError::Conflict(format!(
                "duplicate key in batch: {}",
                doc.key
            )));
        }
        let mut field_names = BTreeSet::new();
        for field in &doc.fields {
            if field.name.trim().is_empty() {
                return Err(CatalogError::Invalid(format!(
                    "empty field name in document {}",
                    doc.key
                )));
            }
            if !field_names.insert(field.name.clone()) {
                return Err(CatalogError::Invalid(format!(
                    "duplicate field {} in document {}",
                    field.name, doc.key
                )));
            }
        }
    }
    Ok(())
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
        let manifest = manifest::read_current(&root)?;
        let mut segments = BTreeMap::new();
        for meta in &manifest.segments {
            let path = root.join("segments").join(&meta.file);
            let segment = read_segment(&path)?;
            if segment.id != meta.id || segment.docs.len() as u32 != meta.docs {
                return Err(CatalogError::Invalid(format!(
                    "segment {} metadata differs from file",
                    meta.id
                )));
            }
            segments.insert(meta.id, Arc::new(segment));
        }
        Ok(Self {
            inner: Arc::new(RwLock::new(State {
                root,
                manifest,
                segments,
                leases: BTreeMap::new(),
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

    /// Commit a batch of documents keyed by their stable `key`.
    ///
    /// This is the primary batch entry point and supports the same atomic
    /// mixed add/replace semantics as [`Catalog::upsert_documents`]: a key not
    /// visible in the current generation is inserted, while a key already live
    /// is replaced by the batch's complete new version under the same stable
    /// key. The whole batch is all-or-nothing and `generation` /
    /// `next_segment_id` advance exactly once on success. Use
    /// [`Catalog::add_documents_strict`] if cross-batch duplicate keys must be
    /// rejected instead of replaced.
    pub fn add_documents(&self, docs: Vec<Document>) -> Result<Generation, CatalogError> {
        self.add_documents_with_fault(docs, FaultPoint::None)
    }

    /// Fault-injecting variant of [`Catalog::add_documents`] with mixed
    /// add/replace semantics.
    pub fn add_documents_with_fault(
        &self,
        docs: Vec<Document>,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        validate_batch(&docs)?;
        let mut state = self.inner.write().unwrap();
        self.commit_batch_locked(&mut state, docs, fault, CommitMode::Upsert)
    }

    /// Strict add-only batch: every key must be absent from the current visible
    /// view; keys that already have a published complete version are rejected
    /// with [`CatalogError::Conflict`]. This preserves the original baseline
    /// add contract; [`Catalog::add_documents`] and
    /// [`Catalog::upsert_documents`] instead replace stable keys.
    pub fn add_documents_strict(&self, docs: Vec<Document>) -> Result<Generation, CatalogError> {
        self.add_documents_strict_with_fault(docs, FaultPoint::None)
    }

    /// Fault-injecting variant of [`Catalog::add_documents_strict`].
    pub fn add_documents_strict_with_fault(
        &self,
        docs: Vec<Document>,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        validate_batch(&docs)?;
        let mut state = self.inner.write().unwrap();
        self.commit_batch_locked(&mut state, docs, fault, CommitMode::AddOnly)
    }

    /// Atomically commit a mixed batch of inserts and replacements keyed by the
    /// document's stable `key`.
    ///
    /// Every document in the batch is validated and indexed into a single new
    /// immutable segment before the manifest switches. A key that already has
    /// a visible version is replaced: the new segment carries the key's one
    /// complete new version and every older occurrence is marked superseded in
    /// the new manifest. Keys new to the index are simply added.
    ///
    /// The whole batch is all-or-nothing: a duplicate key inside the batch, an
    /// illegal key/field, or a failure at a pre-commit fault point returns an
    /// error without advancing `generation` or `next_segment_id`. Snapshots
    /// taken before the commit keep reading their pinned old versions.
    pub fn upsert_documents(&self, docs: Vec<Document>) -> Result<Generation, CatalogError> {
        self.upsert_documents_with_fault(docs, FaultPoint::None)
    }

    /// Same as [`Catalog::upsert_documents`] with an injectable publish fault.
    pub fn upsert_documents_with_fault(
        &self,
        docs: Vec<Document>,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        validate_batch(&docs)?;
        let mut state = self.inner.write().unwrap();
        self.commit_batch_locked(&mut state, docs, fault, CommitMode::Upsert)
    }

    /// Optimistic-concurrency variant of [`Catalog::upsert_documents`]: the
    /// batch is published only when the catalog is still at
    /// `base_generation`. A concurrent delete, replacement batch, add or merge
    /// advances the generation first, so this call fails with
    /// [`CatalogError::Conflict`] and publishes nothing — exactly one of the
    /// conflicting operations wins.
    pub fn upsert_documents_at(
        &self,
        base_generation: Generation,
        docs: Vec<Document>,
    ) -> Result<Generation, CatalogError> {
        self.upsert_documents_at_with_fault(base_generation, docs, FaultPoint::None)
    }

    /// Fault-injecting variant of [`Catalog::upsert_documents_at`].
    pub fn upsert_documents_at_with_fault(
        &self,
        base_generation: Generation,
        docs: Vec<Document>,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        validate_batch(&docs)?;
        let mut state = self.inner.write().unwrap();
        if state.manifest.generation != base_generation {
            return Err(CatalogError::Conflict(format!(
                "catalog generation {} is stale; expected base generation {}",
                state.manifest.generation, base_generation
            )));
        }
        self.commit_batch_locked(&mut state, docs, fault, CommitMode::Upsert)
    }

    /// Alias for [`Catalog::upsert_documents`] emphasizing stable-key
    /// replacement (mixed add/replace batches are supported).
    pub fn replace_documents(&self, docs: Vec<Document>) -> Result<Generation, CatalogError> {
        self.upsert_documents(docs)
    }

    /// Alias for [`Catalog::upsert_documents_with_fault`].
    pub fn replace_documents_with_fault(
        &self,
        docs: Vec<Document>,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        self.upsert_documents_with_fault(docs, fault)
    }

    /// Alias for [`Catalog::upsert_documents`].
    pub fn update_documents(&self, docs: Vec<Document>) -> Result<Generation, CatalogError> {
        self.upsert_documents(docs)
    }

    /// Alias for [`Catalog::upsert_documents_with_fault`].
    pub fn update_documents_with_fault(
        &self,
        docs: Vec<Document>,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        self.upsert_documents_with_fault(docs, fault)
    }

    /// Alias for [`Catalog::upsert_documents`] using put-style wording.
    pub fn put_documents(&self, docs: Vec<Document>) -> Result<Generation, CatalogError> {
        self.upsert_documents(docs)
    }

    /// Short alias for [`Catalog::upsert_documents`].
    pub fn upsert(&self, docs: Vec<Document>) -> Result<Generation, CatalogError> {
        self.upsert_documents(docs)
    }

    /// Short alias for [`Catalog::replace_documents`].
    pub fn replace(&self, docs: Vec<Document>) -> Result<Generation, CatalogError> {
        self.upsert_documents(docs)
    }

    /// Batch-taking alias for [`Catalog::upsert_documents`].
    pub fn upsert_batch(
        &self,
        batch: crate::ingest::DocumentBatch,
    ) -> Result<Generation, CatalogError> {
        self.upsert_documents(batch.into_documents())
    }

    /// Alias for [`Catalog::upsert_documents`] using write-batch wording.
    pub fn write_documents(&self, docs: Vec<Document>) -> Result<Generation, CatalogError> {
        self.upsert_documents(docs)
    }

    fn commit_batch_locked(
        &self,
        state: &mut State,
        docs: Vec<Document>,
        fault: FaultPoint,
        mode: CommitMode,
    ) -> Result<Generation, CatalogError> {
        validate_batch(&docs)?;
        let id = state.manifest.next_segment_id;
        if mode == CommitMode::AddOnly {
            let known = visible_keys(&state.manifest, &state.segments);
            for doc in &docs {
                if known.contains(&doc.key) {
                    return Err(CatalogError::Conflict(format!(
                        "document key already live: {}",
                        doc.key
                    )));
                }
            }
        }
        // Build the single complete segment for the whole batch. Validation and
        // indexing are pure and happen before any manifest/state transition.
        let segment = Segment::build(id, docs, &Analyzer::v2()).map_err(CatalogError::Invalid)?;
        let file = format!("seg-{id:020}.slx");
        write_segment(&state.root.join("segments").join(&file), &segment)?;
        sync_directory(&state.root.join("segments"))?;
        if fault == FaultPoint::AfterSegmentSync {
            return Err(CatalogError::Injected(fault));
        }

        let mut next = state.manifest.clone();
        next.generation += 1;
        next.next_segment_id = id + 1;
        next.segments.push(SegmentMeta {
            id,
            file: file.clone(),
            docs: segment.docs.len() as u32,
            format_version: segment.format_version,
        });
        if mode == CommitMode::Upsert {
            // Every batch key now has its one complete version in segment `id`.
            // Publish that version as the sole visible occurrence: clear any
            // earlier delete tombstone (a put revives a key) and mark every
            // older stored occurrence of the same stable key as superseded.
            for doc in &segment.docs {
                let key = &doc.key;
                next.deleted.remove(key);
                for meta in &next.segments {
                    if meta.id == id {
                        continue;
                    }
                    let holds_key = state
                        .segments
                        .get(&meta.id)
                        .is_some_and(|old| old.docs.iter().any(|d| &d.key == key));
                    if holds_key {
                        next.superseded.insert((meta.id, key.clone()));
                    }
                }
            }
        }
        self.publish_locked(state, next, Some(segment), fault)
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
        let live = visible_keys(&state.manifest, &state.segments);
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

    pub(crate) fn publish_merged(
        &self,
        base: Generation,
        new_segment: Segment,
        retired: &BTreeSet<SegmentId>,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        let mut state = self.inner.write().unwrap();
        if state.manifest.generation != base {
            return Err(CatalogError::Conflict(
                "catalog advanced during merge".into(),
            ));
        }
        let file = format!("seg-{:020}.slx", new_segment.id);
        write_segment(&state.root.join("segments").join(&file), &new_segment)?;
        sync_directory(&state.root.join("segments"))?;
        if fault == FaultPoint::AfterSegmentSync {
            return Err(CatalogError::Injected(fault));
        }
        let mut next = state.manifest.clone();
        next.generation += 1;
        next.next_segment_id = new_segment.id + 1;
        next.segments.retain(|meta| !retired.contains(&meta.id));
        next.segments.push(SegmentMeta {
            id: new_segment.id,
            file,
            docs: new_segment.docs.len() as u32,
            format_version: new_segment.format_version,
        });
        self.publish_locked(&mut state, next, Some(new_segment), fault)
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

    pub fn collect_garbage(&self) -> Result<Vec<PathBuf>, CatalogError> {
        let state = self.inner.read().unwrap();
        let active: BTreeSet<_> = state
            .manifest
            .segments
            .iter()
            .map(|m| m.file.as_str())
            .collect();
        let protected = !state.leases.is_empty();
        if protected {
            return Ok(Vec::new());
        }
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

/// Whether the exact stored occurrence of `key` inside `segment_id` is the
/// published complete version in this manifest.
fn occurrence_visible_in(manifest: &Manifest, segment_id: SegmentId, key: &str) -> bool {
    !manifest.deleted.contains(key) && !manifest.superseded.contains(&(segment_id, key.to_owned()))
}

/// All stable keys that currently have at least one visible complete version.
fn visible_keys(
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
                .flat_map(move |s| s.docs.iter().map(move |doc| (meta.id, doc)))
        })
        .filter(|(segment_id, doc)| occurrence_visible_in(manifest, *segment_id, &doc.key))
        .map(|(_, doc)| doc.key.clone())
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

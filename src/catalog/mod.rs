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

#[derive(Clone, Debug)]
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

    /// Wraps a shared catalog state handle (used by [`Snapshot`] to open a
    /// cursor pinned to its own generation without duplicating state).
    pub(crate) fn from_inner(inner: Arc<RwLock<State>>) -> Self {
        Self { inner }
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

    /// Opens a snapshot fixed at an arbitrary published generation.
    ///
    /// The current generation is served from the in-memory state; older
    /// generations are reconstructed from their immutable versioned manifest
    /// and the segment files it names. This is the recovery path used by
    /// resumable cursors after a restart or after the catalog has advanced.
    /// A missing/corrupt manifest or segment file is returned as an error so
    /// callers can reject the cursor instead of silently reading a new view.
    pub fn snapshot_at(&self, generation: Generation) -> Result<Snapshot, CatalogError> {
        if self.generation() == generation {
            return Ok(self.snapshot());
        }
        let root = self.root();
        let manifest = manifest::read_versioned(&root, generation)?;
        if manifest.generation != generation {
            return Err(CatalogError::Invalid(format!(
                "versioned manifest {} declares generation {}",
                generation, manifest.generation
            )));
        }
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
        let mut state = self.inner.write().unwrap();
        *state.leases.entry(generation).or_default() += 1;
        Ok(Snapshot::new(
            self.inner.clone(),
            generation,
            manifest,
            segments,
        ))
    }

    pub fn add_documents(&self, docs: Vec<Document>) -> Result<Generation, CatalogError> {
        self.add_documents_with_fault(docs, FaultPoint::None)
    }

    pub fn add_documents_with_fault(
        &self,
        docs: Vec<Document>,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        let (base, id, root, known_keys) = {
            let state = self.inner.read().unwrap();
            let known = live_keys(&state.manifest, &state.segments);
            (
                state.manifest.generation,
                state.manifest.next_segment_id,
                state.root.clone(),
                known,
            )
        };
        if docs.is_empty() {
            return Err(CatalogError::Invalid("empty document batch".into()));
        }
        let mut batch_keys = BTreeSet::new();
        for doc in &docs {
            if known_keys.contains(&doc.key) {
                return Err(CatalogError::Conflict(format!(
                    "document key already live: {}",
                    doc.key
                )));
            }
            if !batch_keys.insert(doc.key.clone()) {
                return Err(CatalogError::Conflict(format!(
                    "duplicate key in batch: {}",
                    doc.key
                )));
            }
        }
        let segment = Segment::build(id, docs, &Analyzer::v2()).map_err(CatalogError::Invalid)?;
        let file = format!("seg-{id:020}.slx");
        write_segment(&root.join("segments").join(&file), &segment)?;
        sync_directory(&root.join("segments"))?;
        if fault == FaultPoint::AfterSegmentSync {
            return Err(CatalogError::Injected(fault));
        }

        let mut state = self.inner.write().unwrap();
        if state.manifest.generation != base {
            return Err(CatalogError::Conflict(
                "catalog advanced while segment was built".into(),
            ));
        }
        let mut next = state.manifest.clone();
        next.generation += 1;
        next.next_segment_id = id + 1;
        next.segments.push(SegmentMeta {
            id,
            file,
            docs: segment.docs.len() as u32,
            format_version: segment.format_version,
        });
        self.publish_locked(&mut state, next, Some(segment), fault)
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
        // Expire/prune cursor records first; their generations then stop
        // protecting old segment files. This is durable across restarts.
        let cursor_leases =
            crate::cursor::store::active_leases(&self.root(), crate::cursor::now_ms())?;
        let state = self.inner.read().unwrap();
        let mut protected: BTreeSet<String> = state
            .manifest
            .segments
            .iter()
            .map(|m| m.file.clone())
            .collect();
        // If a pinned generation's manifest cannot be read, we cannot name its
        // files: be conservative and protect every segment file rather than
        // violate a valid cursor's pin.
        let mut protect_all = false;
        for generation in state.leases.keys() {
            protect_generation_files(&state.root, *generation, &mut protected, &mut protect_all);
        }
        for lease in &cursor_leases {
            protect_generation_files(
                &state.root,
                lease.generation,
                &mut protected,
                &mut protect_all,
            );
        }
        let mut removed = Vec::new();
        for entry in fs::read_dir(state.root.join("segments"))? {
            let path = entry?.path();
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.ends_with(".slx") && (protect_all || !protected.contains(name)) {
                fs::remove_file(&path)?;
                removed.push(path);
            }
        }
        Ok(removed)
    }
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

/// Adds every segment file named by a generation's immutable manifest to the
/// GC protection set. An unreadable manifest flips `protect_all` so a valid
/// cursor/lease can never have its files swept through a naming gap.
fn protect_generation_files(
    root: &Path,
    generation: Generation,
    protected: &mut BTreeSet<String>,
    protect_all: &mut bool,
) {
    match manifest::read_versioned(root, generation) {
        Ok(manifest) => {
            for meta in &manifest.segments {
                protected.insert(meta.file.clone());
            }
        }
        Err(_) => {
            *protect_all = true;
        }
    }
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

//! Recovery for a lost or corrupted CURRENT pointer.
//!
//! The directory keeps every published `manifests/manifest-*.txt`, so when
//! CURRENT is missing or unreadable the previous versions are still on disk.
//! Recovery is two-step: [`inspect`] is strictly read-only and reports which
//! versions are eligible; [`apply`] requires the caller to name the confirmed
//! generation and only proceeds if it is still the unique verified candidate.
//!
//! A version is eligible only when its segment files verify, its deletion
//! view applies cleanly, and it was provably published: either CURRENT names
//! it, or a later intact manifest file exists (a process can only have
//! written that later manifest after completing the earlier publish). A
//! manifest that looks complete but was never published — for example one
//! left behind by a crash between the manifest write and the pointer swap —
//! is never enabled.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::catalog::manifest::{self, Manifest};
use crate::catalog::{Catalog, CatalogError};
use crate::model::Generation;
use crate::postings::Segment;
use crate::postings::codec::read_segment;
use crate::verify::{self, VerificationReport};

const POINTER_SAMPLE_LIMIT: usize = 4096;

/// What the CURRENT pointer looks like on disk, without trusting it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CurrentState {
    /// No CURRENT file exists.
    Missing,
    /// CURRENT names a manifest that exists and decodes.
    Valid { generation: Generation, name: String },
    /// CURRENT names a manifest file that is not on disk.
    Dangling { name: String },
    /// CURRENT exists but is not a usable pointer (garbage, empty, too long).
    InvalidPointer { length: u64, sample: Vec<u8> },
    /// CURRENT names a manifest that exists but does not decode.
    UnreadableManifest { name: String, detail: String },
}

impl fmt::Display for CurrentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(f, "missing"),
            Self::Valid { generation, name } => {
                write!(f, "valid, generation {generation} ({name})")
            }
            Self::Dangling { name } => write!(f, "dangling, names absent file {name}"),
            Self::InvalidPointer { length, .. } => {
                write!(f, "invalid pointer content ({length} bytes)")
            }
            Self::UnreadableManifest { name, detail } => {
                write!(f, "names {name} which does not decode: {detail}")
            }
        }
    }
}

/// Evidence that a manifest generation was successfully published.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Publication {
    /// CURRENT points at this manifest file.
    NamedByCurrent,
    /// CURRENT names the given generation: its pointer rename completed, so
    /// that generation and every earlier one were published, even if some
    /// manifest files were lost since.
    CoveredByCurrent(Generation),
    /// A later intact manifest file exists; its writer must have completed
    /// this generation's publish before reaching its own.
    SupersededBy(Generation),
    /// No evidence the generation was ever published.
    Unproven,
}

/// Audit of one manifest file found in the directory.
#[derive(Clone, Debug)]
pub struct ManifestAssessment {
    pub file: String,
    /// Generation encoded in the file name.
    pub name_generation: Generation,
    /// Decoded manifest, if the file parses.
    pub manifest: Option<Manifest>,
    pub publication: Publication,
    /// Verification failures; empty means segments and deletion view verify.
    pub problems: Vec<String>,
    pub live_documents: usize,
    pub eligible: bool,
}

/// What inspection concluded the recovery entry point should do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryDecision {
    /// CURRENT is valid; there is nothing to recover.
    NotNeeded,
    /// Exactly one generation is the latest eligible version.
    Propose(Generation),
    /// No unique candidate; the status quo is kept and evidence is listed.
    Unresolved,
}

/// Read-only result of scanning an index directory.
#[derive(Clone, Debug)]
pub struct RecoveryReport {
    pub root: PathBuf,
    pub current: CurrentState,
    pub assessments: Vec<ManifestAssessment>,
    pub evidence: Vec<String>,
    pub decision: RecoveryDecision,
}

impl fmt::Display for RecoveryReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "index: {}", self.root.display())?;
        writeln!(f, "CURRENT: {}", self.current)?;
        writeln!(f, "manifests ({}):", self.assessments.len())?;
        for a in &self.assessments {
            match &a.manifest {
                Some(m) => writeln!(
                    f,
                    "  {}: generation={} segments={} deleted={} live={}",
                    a.file,
                    m.generation,
                    m.segments.len(),
                    m.deleted.len(),
                    a.live_documents
                )?,
                None => writeln!(f, "  {}: unreadable", a.file)?,
            }
            let publication = match &a.publication {
                Publication::NamedByCurrent => "published (named by CURRENT)".to_string(),
                Publication::CoveredByCurrent(g) => {
                    format!("published (CURRENT names generation {g})")
                }
                Publication::SupersededBy(g) => format!("published (superseded by generation {g})"),
                Publication::Unproven => "not proven published".to_string(),
            };
            writeln!(f, "    publication: {publication}")?;
            if a.problems.is_empty() {
                writeln!(f, "    verification: ok")?;
            } else {
                for problem in &a.problems {
                    writeln!(f, "    problem: {problem}")?;
                }
            }
            writeln!(
                f,
                "    eligible: {}",
                if a.eligible { "yes" } else { "no" }
            )?;
        }
        if !self.evidence.is_empty() {
            writeln!(f, "evidence:")?;
            for line in &self.evidence {
                writeln!(f, "  - {line}")?;
            }
        }
        match self.decision {
            RecoveryDecision::NotNeeded => {
                writeln!(f, "decision: CURRENT is valid; no recovery needed")
            }
            RecoveryDecision::Propose(g) => {
                writeln!(f, "decision: restore generation {g}")?;
                writeln!(
                    f,
                    "confirm with: segmentlex recover {} --apply {g}",
                    self.root.display()
                )
            }
            RecoveryDecision::Unresolved => {
                writeln!(f, "decision: keep current state (no unique eligible candidate)")
            }
        }
    }
}

/// Outcome of a successful, confirmed recovery.
#[derive(Clone, Debug)]
pub struct RecoveryOutcome {
    pub restored: Generation,
    /// Verification of the restored generation through the production reader.
    pub verification: VerificationReport,
}

/// Strictly read-only scan of an index directory: classifies CURRENT, audits
/// every retained manifest, and derives the unique recovery candidate if one
/// exists. Never creates, modifies, or deletes anything.
pub fn inspect(root: impl AsRef<Path>) -> Result<RecoveryReport, CatalogError> {
    let root = root.as_ref().to_path_buf();
    let current = read_current_state(&root);
    let mut evidence = Vec::new();

    if let Ok(body) = fs::read_to_string(root.join("CURRENT.tmp")) {
        evidence.push(format!(
            "CURRENT.tmp names {:?}: a pointer swap was interrupted before the rename",
            body.trim()
        ));
    }

    let manifests_dir = root.join("manifests");
    let mut files: Vec<(Generation, String)> = Vec::new();
    match fs::read_dir(&manifests_dir) {
        Ok(entries) => {
            for entry in entries {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if let Some(generation) = manifest::parse_file_name(&name) {
                    files.push((generation, name));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            evidence.push("manifests directory is missing".into());
        }
        Err(e) => return Err(e.into()),
    }
    files.sort();

    let mut cache: BTreeMap<String, Result<Arc<Segment>, String>> = BTreeMap::new();
    let mut assessments = Vec::new();
    for (name_generation, file) in &files {
        let mut problems = Vec::new();
        let mut decoded = None;
        let mut live_documents = 0;
        match fs::read(manifests_dir.join(file)) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(body) => match manifest::decode(&body) {
                    Ok(m) => {
                        verify_manifest(
                            &root,
                            &m,
                            *name_generation,
                            &mut cache,
                            &mut problems,
                            &mut live_documents,
                        );
                        decoded = Some(m);
                    }
                    Err(e) => problems.push(format!("manifest does not decode: {e}")),
                },
                Err(_) => problems.push("manifest is not UTF-8".into()),
            },
            Err(e) => problems.push(format!("manifest cannot be read: {e}")),
        }
        assessments.push(ManifestAssessment {
            file: file.clone(),
            name_generation: *name_generation,
            manifest: decoded,
            publication: Publication::Unproven,
            problems,
            live_documents,
            eligible: false,
        });
    }

    // Two files claiming the same generation conflict; neither side of the
    // conflict may be enabled.
    let mut claims: BTreeMap<Generation, usize> = BTreeMap::new();
    for a in &assessments {
        if let Some(m) = &a.manifest {
            *claims.entry(m.generation).or_default() += 1;
        }
    }
    for (generation, count) in &claims {
        if *count > 1 {
            evidence.push(format!(
                "generation {generation} is claimed by {count} manifest files"
            ));
            for a in &mut assessments {
                if a.manifest.as_ref().is_some_and(|m| m.generation == *generation) {
                    a.problems.push(format!(
                        "generation {generation} is claimed by more than one manifest file"
                    ));
                }
            }
        }
    }

    // Publication evidence. A CURRENT that parses as a manifest file name
    // proves its generation and every earlier one was published: the pointer
    // content only appears after the rename completes. An intact manifest
    // file (name matches content) proves every strictly earlier generation
    // was published, because its writer had to complete those publishes
    // before reaching its own generation.
    let intact: BTreeSet<Generation> = assessments
        .iter()
        .filter_map(|a| {
            a.manifest
                .as_ref()
                .filter(|m| m.generation == a.name_generation)
                .map(|m| m.generation)
        })
        .collect();
    let current_name = match &current {
        CurrentState::Valid { name, .. } => Some(name.as_str()),
        _ => None,
    };
    let current_horizon = match &current {
        CurrentState::Valid { name, .. }
        | CurrentState::Dangling { name }
        | CurrentState::UnreadableManifest { name, .. } => manifest::parse_file_name(name),
        _ => None,
    };
    if let CurrentState::Dangling { name } = &current {
        if current_horizon.is_some() {
            evidence.push(format!(
                "CURRENT points at {name} which is missing; that generation and earlier ones were published"
            ));
        }
    }
    for a in &mut assessments {
        a.publication = if current_name == Some(a.file.as_str()) {
            Publication::NamedByCurrent
        } else if let Some(m) = &a.manifest {
            match current_horizon.filter(|c| m.generation <= *c) {
                Some(c) => Publication::CoveredByCurrent(c),
                None => match intact.iter().rev().find(|g| **g > m.generation) {
                    Some(g) => Publication::SupersededBy(*g),
                    None => Publication::Unproven,
                },
            }
        } else {
            Publication::Unproven
        };
        a.eligible =
            a.manifest.is_some() && a.problems.is_empty() && a.publication != Publication::Unproven;
        if a.manifest.is_some() && a.publication == Publication::Unproven {
            evidence.push(format!(
                "generation {} looks complete but was never published (no CURRENT reference, no later intact manifest)",
                a.manifest.as_ref().unwrap().generation
            ));
        }
    }

    record_structural_evidence(&root, &files, &assessments, &current, &mut evidence)?;

    let decision = if matches!(current, CurrentState::Valid { .. }) {
        RecoveryDecision::NotNeeded
    } else {
        match assessments
            .iter()
            .filter(|a| a.eligible)
            .filter_map(|a| a.manifest.as_ref().map(|m| m.generation))
            .max()
        {
            Some(g) => RecoveryDecision::Propose(g),
            None => RecoveryDecision::Unresolved,
        }
    };

    Ok(RecoveryReport {
        root,
        current,
        assessments,
        evidence,
        decision,
    })
}

/// Confirmed recovery: restores CURRENT to the generation the caller reviewed
/// during [`inspect`]. Fails without touching anything when `expect` is not
/// the unique eligible candidate. While waiting for confirmation another
/// process may publish a new generation; the pointer swap is serialized with
/// the publish path and the candidate is re-derived under the lock, so a
/// stale recovery aborts instead of overwriting the newer generation.
pub fn apply(root: impl AsRef<Path>, expect: Generation) -> Result<RecoveryOutcome, CatalogError> {
    let root = root.as_ref().to_path_buf();
    let plan = inspect(&root)?;
    let RecoveryDecision::Propose(candidate) = plan.decision else {
        return Err(CatalogError::Conflict(format!(
            "no unique recovery candidate at {}; run inspect for evidence",
            root.display()
        )));
    };
    if candidate != expect {
        return Err(CatalogError::Conflict(format!(
            "confirmation names generation {expect} but the verified candidate is {candidate}"
        )));
    }

    let _guard = manifest::lock_pointer(&root)?;
    let fresh = inspect(&root)?;
    if fresh.current != plan.current {
        return Err(CatalogError::Conflict(
            "CURRENT changed while confirmation was pending; recovery aborted".into(),
        ));
    }
    if fresh.decision != RecoveryDecision::Propose(expect) {
        return Err(CatalogError::Conflict(
            "recovery candidate changed while confirmation was pending; recovery aborted".into(),
        ));
    }
    manifest::write_pointer_locked(&root, &manifest::file_name(expect))?;

    // Validate the restored state through the production open path so queries
    // and highlights are exactly those of the selected version.
    let catalog = Catalog::open(&root)?;
    let snapshot = catalog.snapshot();
    if snapshot.generation() != expect {
        return Err(CatalogError::Invalid(format!(
            "restored pointer yields generation {} instead of {expect}",
            snapshot.generation()
        )));
    }
    let verification = verify::verify_snapshot(&snapshot);
    if !verification.is_valid() {
        return Err(CatalogError::Invalid(format!(
            "restored generation {expect} failed verification: {verification}"
        )));
    }
    Ok(RecoveryOutcome {
        restored: expect,
        verification,
    })
}

fn read_current_state(root: &Path) -> CurrentState {
    let path = root.join("CURRENT");
    let (length, sample) = match read_pointer_sample(&path) {
        Ok(value) => value,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return CurrentState::Missing,
        Err(e) => {
            return CurrentState::UnreadableManifest {
                name: "CURRENT".into(),
                detail: e.to_string(),
            }
        }
    };
    let whole_file = length as usize == sample.len();
    let Ok(text) = std::str::from_utf8(&sample) else {
        return CurrentState::InvalidPointer { length, sample };
    };
    if !whole_file {
        return CurrentState::InvalidPointer { length, sample };
    }
    let name = text.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return CurrentState::InvalidPointer { length, sample };
    }
    match fs::read_to_string(root.join("manifests").join(name)) {
        Ok(body) => match manifest::decode(&body) {
            Ok(m) => CurrentState::Valid {
                generation: m.generation,
                name: name.to_owned(),
            },
            Err(e) => CurrentState::UnreadableManifest {
                name: name.to_owned(),
                detail: e.to_string(),
            },
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => CurrentState::Dangling {
            name: name.to_owned(),
        },
        Err(e) => CurrentState::UnreadableManifest {
            name: name.to_owned(),
            detail: e.to_string(),
        },
    }
}

fn read_pointer_sample(path: &Path) -> io::Result<(u64, Vec<u8>)> {
    let length = fs::metadata(path)?.len();
    let mut sample = vec![0u8; length.min(POINTER_SAMPLE_LIMIT as u64) as usize];
    File::open(path)?.read_exact(&mut sample)?;
    Ok((length, sample))
}

fn verify_manifest(
    root: &Path,
    m: &Manifest,
    name_generation: Generation,
    cache: &mut BTreeMap<String, Result<Arc<Segment>, String>>,
    problems: &mut Vec<String>,
    live_documents: &mut usize,
) {
    if m.generation != name_generation {
        problems.push(format!(
            "content generation {} does not match file name generation {name_generation}",
            m.generation
        ));
        return;
    }
    if let Some(bad) = m.segments.iter().find(|s| s.id >= m.next_segment_id) {
        problems.push(format!(
            "segment id {} is not below next_segment_id {}",
            bad.id, m.next_segment_id
        ));
    }
    if m.deleted.iter().any(|k| k.is_empty()) {
        problems.push("deletion view contains an empty document key".into());
    }
    let mut segments = Vec::with_capacity(m.segments.len());
    let mut segments_ok = true;
    for meta in &m.segments {
        let segment = cache
            .entry(meta.file.clone())
            .or_insert_with(|| {
                read_segment(&root.join("segments").join(&meta.file))
                    .map(Arc::new)
                    .map_err(|e| e.to_string())
            })
            .clone();
        match segment {
            Ok(segment) => {
                if segment.id != meta.id {
                    problems.push(format!(
                        "segment {} id {} differs from manifest id {}",
                        meta.file, segment.id, meta.id
                    ));
                }
                if segment.docs.len() as u32 != meta.docs {
                    problems.push(format!(
                        "segment {} holds {} documents, manifest says {}",
                        meta.file,
                        segment.docs.len(),
                        meta.docs
                    ));
                }
                if segment.format_version != meta.format_version {
                    problems.push(format!(
                        "segment {} format {} differs from manifest format {}",
                        meta.file, segment.format_version, meta.format_version
                    ));
                }
                segments.push(segment);
            }
            Err(e) => {
                problems.push(format!("segment {} cannot be verified: {e}", meta.file));
                segments_ok = false;
            }
        }
    }
    if !segments_ok {
        return;
    }
    let refs: Vec<&Segment> = segments.iter().map(AsRef::as_ref).collect();
    let report = verify::verify_view(m, &refs);
    if !report.is_valid() {
        for issue in report.issues.iter().take(3) {
            problems.push(format!("view verification: {}", issue.message));
        }
        if report.issues.len() > 3 {
            problems.push(format!("view verification: {} issues in total", report.issues.len()));
        }
    }
    *live_documents = refs
        .iter()
        .flat_map(|s| s.docs.iter())
        .filter(|d| !m.deleted.contains(&d.key))
        .count();
}

fn record_structural_evidence(
    root: &Path,
    files: &[(Generation, String)],
    assessments: &[ManifestAssessment],
    current: &CurrentState,
    evidence: &mut Vec<String>,
) -> Result<(), CatalogError> {
    if let (Some(first), Some(last)) = (
        files.iter().map(|(g, _)| *g).min(),
        files.iter().map(|(g, _)| *g).max(),
    ) {
        let have: BTreeSet<Generation> = files.iter().map(|(g, _)| *g).collect();
        let missing: Vec<Generation> = (first..=last).filter(|g| !have.contains(g)).collect();
        if !missing.is_empty() {
            let shown: Vec<String> = missing.iter().take(8).map(u64::to_string).collect();
            evidence.push(format!(
                "no manifest file for generation(s) {}{}",
                shown.join(", "),
                if missing.len() > 8 { ", ..." } else { "" }
            ));
        }
    }
    if let CurrentState::Valid { generation, .. } = current {
        if let Some(later) = files.iter().map(|(g, _)| *g).max().filter(|g| *g > *generation) {
            evidence.push(format!(
                "CURRENT is valid at generation {generation} but manifest files up to generation {later} exist"
            ));
        }
    }
    let referenced: BTreeSet<&str> = assessments
        .iter()
        .filter_map(|a| a.manifest.as_ref())
        .flat_map(|m| m.segments.iter().map(|s| s.file.as_str()))
        .collect();
    let mut orphans = Vec::new();
    match fs::read_dir(root.join("segments")) {
        Ok(entries) => {
            for entry in entries {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if name.ends_with(".slx") && !referenced.contains(name.as_str()) {
                    orphans.push(name);
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if !orphans.is_empty() {
        orphans.sort();
        evidence.push(format!(
            "{} segment file(s) are not referenced by any manifest: {}{}",
            orphans.len(),
            orphans
                .iter()
                .take(4)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            if orphans.len() > 4 { ", ..." } else { "" }
        ));
    }
    Ok(())
}

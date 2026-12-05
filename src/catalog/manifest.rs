use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use super::{CatalogError, FaultPoint};
use crate::model::Generation;
use crate::postings::SegmentId;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentMeta {
    pub id: SegmentId,
    pub file: String,
    pub docs: u32,
    pub format_version: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Manifest {
    pub generation: Generation,
    pub next_segment_id: SegmentId,
    pub segments: Vec<SegmentMeta>,
    pub deleted: BTreeSet<String>,
}

impl Manifest {
    pub fn empty() -> Self {
        Self {
            generation: 0,
            next_segment_id: 1,
            segments: Vec::new(),
            deleted: BTreeSet::new(),
        }
    }
}

pub fn file_name(generation: Generation) -> String {
    format!("manifest-{generation:020}.txt")
}

pub fn parse_file_name(name: &str) -> Option<Generation> {
    let digits = name.strip_prefix("manifest-")?.strip_suffix(".txt")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Serializes CURRENT pointer swaps across processes. The lock is released
/// when the returned file is dropped, including on process death.
pub fn lock_pointer(root: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("CURRENT.lock"))?;
    file.lock()?;
    Ok(file)
}

/// Atomically points CURRENT at an existing manifest file. The caller must
/// hold the pointer lock (see [`lock_pointer`]).
pub fn write_pointer_locked(root: &Path, name: &str) -> io::Result<()> {
    let pointer_temp = root.join("CURRENT.tmp");
    write_sync(&pointer_temp, name.as_bytes())?;
    fs::rename(&pointer_temp, root.join("CURRENT"))?;
    #[cfg(unix)]
    File::open(root)?.sync_all()?;
    Ok(())
}

pub fn write_current(
    root: &Path,
    manifest: &Manifest,
    fault: FaultPoint,
) -> Result<(), CatalogError> {
    let body = encode(manifest);
    let manifests = root.join("manifests");
    fs::create_dir_all(&manifests)?;
    let versioned = manifests.join(file_name(manifest.generation));
    write_sync(&versioned, body.as_bytes())?;
    if fault == FaultPoint::AfterManifestWrite {
        return Err(CatalogError::Injected(fault));
    }
    let name = versioned.file_name().unwrap().to_string_lossy().into_owned();
    let _guard = lock_pointer(root)?;
    write_pointer_locked(root, &name)?;
    Ok(())
}

pub fn read_current(root: &Path) -> io::Result<Manifest> {
    let pointer = fs::read_to_string(root.join("CURRENT"))?;
    let name = pointer.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Err(invalid("invalid CURRENT pointer"));
    }
    let body = fs::read_to_string(root.join("manifests").join(name))?;
    decode(&body)
}

fn encode(m: &Manifest) -> String {
    let mut out = format!(
        "segmentlex-manifest-v1\ngeneration\t{}\nnext_segment_id\t{}\n",
        m.generation, m.next_segment_id
    );
    for segment in &m.segments {
        out.push_str(&format!(
            "segment\t{}\t{}\t{}\t{}\n",
            segment.id,
            segment.docs,
            segment.format_version,
            hex(segment.file.as_bytes())
        ));
    }
    for key in &m.deleted {
        out.push_str(&format!("deleted\t{}\n", hex(key.as_bytes())));
    }
    out
}

pub fn decode(body: &str) -> io::Result<Manifest> {
    let mut lines = body.lines();
    if lines.next() != Some("segmentlex-manifest-v1") {
        return Err(invalid("unknown manifest header"));
    }
    let generation = parse_pair(lines.next(), "generation")?;
    let next_segment_id = parse_pair(lines.next(), "next_segment_id")?;
    let mut segments = Vec::new();
    let mut deleted = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for line in lines {
        let parts: Vec<_> = line.split('\t').collect();
        match parts.as_slice() {
            ["segment", id, docs, version, file] => {
                let id = parse(id)?;
                if !ids.insert(id) {
                    return Err(invalid("duplicate segment id"));
                }
                segments.push(SegmentMeta {
                    id,
                    docs: parse(docs)?,
                    format_version: parse(version)?,
                    file: String::from_utf8(unhex(file)?)
                        .map_err(|_| invalid("segment filename is not UTF-8"))?,
                });
            }
            ["deleted", key] => {
                deleted.insert(
                    String::from_utf8(unhex(key)?)
                        .map_err(|_| invalid("document key is not UTF-8"))?,
                );
            }
            _ => return Err(invalid("malformed manifest line")),
        }
    }
    Ok(Manifest {
        generation,
        next_segment_id,
        segments,
        deleted,
    })
}

fn parse_pair<T: std::str::FromStr>(line: Option<&str>, label: &str) -> io::Result<T> {
    let line = line.ok_or_else(|| invalid("manifest is truncated"))?;
    let mut p = line.split('\t');
    if p.next() != Some(label) {
        return Err(invalid("manifest field out of order"));
    }
    parse(p.next().ok_or_else(|| invalid("manifest value missing"))?)
}
fn parse<T: std::str::FromStr>(s: &str) -> io::Result<T> {
    s.parse().map_err(|_| invalid("invalid manifest number"))
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn write_sync(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut f = File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}
fn hex(value: &[u8]) -> String {
    const H: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(value.len() * 2);
    for b in value {
        out.push(H[(b >> 4) as usize] as char);
        out.push(H[(b & 15) as usize] as char);
    }
    out
}
fn unhex(value: &str) -> io::Result<Vec<u8>> {
    if value.len() % 2 != 0 {
        return Err(invalid("invalid hex"));
    }
    (0..value.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&value[i..i + 2], 16).map_err(|_| invalid("invalid hex")))
        .collect()
}

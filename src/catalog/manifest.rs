use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

use crate::model::Generation;
use crate::postings::SegmentId;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentMeta {
    pub id: SegmentId,
    pub file: String,
    pub docs: u32,
    pub format_version: u16,
}

/// Identifies one stored document occurrence: the copy of `key` inside the
/// segment with `SegmentId`. A stable key may have several immutable
/// occurrences after replacements; the manifest marks every occurrence that is
/// no longer the published complete version with a `superseded` entry.
pub type SupersededOccurrence = (SegmentId, String);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Manifest {
    pub generation: Generation,
    pub next_segment_id: SegmentId,
    pub segments: Vec<SegmentMeta>,
    /// Keys removed by explicit deletes. Key-level tombstones hide every
    /// occurrence of the key.
    pub deleted: BTreeSet<String>,
    /// Old occurrences of a stable key that were replaced by a newer complete
    /// version in a later segment. Each entry is `(segment_id, key)`.
    pub superseded: BTreeSet<SupersededOccurrence>,
}

impl Manifest {
    pub fn empty() -> Self {
        Self {
            generation: 0,
            next_segment_id: 1,
            segments: Vec::new(),
            deleted: BTreeSet::new(),
            superseded: BTreeSet::new(),
        }
    }
}

pub fn write_current(root: &Path, manifest: &Manifest) -> io::Result<()> {
    let body = encode(manifest);
    let manifests = root.join("manifests");
    fs::create_dir_all(&manifests)?;
    let versioned = manifests.join(format!("manifest-{:020}.txt", manifest.generation));
    write_sync(&versioned, body.as_bytes())?;
    let pointer_temp = root.join("CURRENT.tmp");
    write_sync(
        &pointer_temp,
        versioned.file_name().unwrap().to_string_lossy().as_bytes(),
    )?;
    fs::rename(&pointer_temp, root.join("CURRENT"))?;
    #[cfg(unix)]
    File::open(root)?.sync_all()?;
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
    for (segment, key) in &m.superseded {
        out.push_str(&format!(
            "superseded\t{}\t{}\n",
            segment,
            hex(key.as_bytes())
        ));
    }
    out
}

fn decode(body: &str) -> io::Result<Manifest> {
    let mut lines = body.lines();
    match lines.next() {
        Some("segmentlex-manifest-v1") | Some("segmentlex-manifest-v2") => {}
        _ => return Err(invalid("unknown manifest header")),
    }
    let generation = parse_pair(lines.next(), "generation")?;
    let next_segment_id = parse_pair(lines.next(), "next_segment_id")?;
    let mut segments = Vec::new();
    let mut deleted = BTreeSet::new();
    let mut superseded = BTreeSet::new();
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
            ["superseded", segment, key] => {
                let segment = parse(segment)?;
                let key = String::from_utf8(unhex(key)?)
                    .map_err(|_| invalid("superseded document key is not UTF-8"))?;
                superseded.insert((segment, key));
            }
            _ => return Err(invalid("malformed manifest line")),
        }
    }
    Ok(Manifest {
        generation,
        next_segment_id,
        segments,
        deleted,
        superseded,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_round_trips_superseded_occurrences_and_unicode_keys() {
        let mut manifest = Manifest::empty();
        manifest.generation = 7;
        manifest.next_segment_id = 9;
        manifest.segments.push(SegmentMeta {
            id: 1,
            file: "seg-00000000000000000001.slx".into(),
            docs: 2,
            format_version: 2,
        });
        manifest.deleted.insert("gone".into());
        manifest.superseded.insert((1, "café-键".to_owned()));
        manifest.superseded.insert((3, "a".to_owned()));

        let decoded = decode(&encode(&manifest)).unwrap();
        assert_eq!(decoded, manifest);
        assert!(decoded.superseded.contains(&(1, "café-键".to_owned())));
    }

    #[test]
    fn baseline_manifest_without_superseded_lines_still_decodes() {
        let body = "segmentlex-manifest-v1\n\
                    generation\t2\n\
                    next_segment_id\t3\n\
                    segment\t1\t4\t2\t7365672d303030312e736c78\n\
                    deleted\t62\n";
        let manifest = decode(body).unwrap();
        assert_eq!(manifest.generation, 2);
        assert_eq!(manifest.next_segment_id, 3);
        assert_eq!(manifest.segments.len(), 1);
        assert_eq!(manifest.segments[0].id, 1);
        assert_eq!(manifest.segments[0].file, "seg-0001.slx");
        assert!(manifest.deleted.contains("b"));
        assert!(manifest.superseded.is_empty());
    }

    #[test]
    fn unknown_manifest_lines_are_rejected() {
        assert!(
            decode("segmentlex-manifest-v1\ngeneration\t0\nnext_segment_id\t1\nfrobnicate\n")
                .is_err()
        );
    }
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

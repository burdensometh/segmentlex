//! Stable binary segment codec. V1 stores absolute positions; V2 stores deltas.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

use super::{Posting, PostingKey, Segment};
use crate::model::{Field, FieldStats, StoredDocument, TextRange};

const MAGIC_V1: &[u8; 8] = b"SEGLX01\0";
const MAGIC_V2: &[u8; 8] = b"SEGLX02\0";
const MAGIC_V3: &[u8; 8] = b"SEGLX03\0";

pub fn write_segment(path: &Path, segment: &Segment) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    let mut writer = BufWriter::new(File::create(&temp)?);
    let format_version = segment.format_version;
    writer.write_all(magic_for(format_version))?;
    write_u64(&mut writer, segment.id)?;
    write_u16(&mut writer, segment.analyzer_version)?;
    if format_version == 3 {
        if segment.synonym_version == 0 {
            return Err(invalid("v3 segment must declare a synonym version"));
        }
        write_u16(&mut writer, segment.synonym_version)?;
    }
    write_u32(&mut writer, segment.docs.len() as u32)?;
    for doc in &segment.docs {
        write_string(&mut writer, &doc.key)?;
        write_u32(&mut writer, doc.fields.len() as u32)?;
        for field in &doc.fields {
            write_string(&mut writer, &field.name)?;
            write_bytes(&mut writer, field.text.as_bytes())?;
            write_u32(
                &mut writer,
                doc.field_stats
                    .get(&field.name)
                    .map(|s| s.token_count)
                    .unwrap_or(0),
            )?;
        }
    }
    write_u32(&mut writer, segment.postings.len() as u32)?;
    for (key, list) in &segment.postings {
        write_string(&mut writer, &key.field)?;
        write_string(&mut writer, &key.term)?;
        write_u32(&mut writer, list.len() as u32)?;
        for posting in list {
            write_u32(&mut writer, posting.doc)?;
            write_u32(&mut writer, posting.positions.len() as u32)?;
            let mut previous = 0u32;
            for (idx, value) in posting.positions.iter().enumerate() {
                let encoded = if format_version == 1 || idx == 0 {
                    *value
                } else {
                    value.checked_sub(previous).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "positions not sorted")
                    })?
                };
                write_u32(&mut writer, encoded)?;
                previous = *value;
            }
            write_u32(&mut writer, posting.offsets.len() as u32)?;
            for range in &posting.offsets {
                write_u32(&mut writer, range.start)?;
                write_u32(&mut writer, range.end)?;
            }
        }
    }
    writer.flush()?;
    writer.get_ref().sync_all()?;
    drop(writer);
    fs::rename(temp, path)
}

pub fn read_segment(path: &Path) -> io::Result<Segment> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut magic = [0u8; 8];
    reader.read_exact(&mut magic)?;
    let version = if &magic == MAGIC_V1 {
        1
    } else if &magic == MAGIC_V2 {
        2
    } else if &magic == MAGIC_V3 {
        3
    } else {
        return Err(invalid("unknown segment magic"));
    };
    let id = read_u64(&mut reader)?;
    let analyzer_version = read_u16(&mut reader)?;
    let synonym_version = if version == 3 {
        let stored = read_u16(&mut reader)?;
        if stored == 0 {
            return Err(invalid(
                "v3 segment must declare a non-zero synonym version",
            ));
        }
        stored
    } else {
        0
    };
    let doc_count = checked_count(read_u32(&mut reader)?, 10_000_000)?;
    let mut docs = Vec::with_capacity(doc_count);
    for _ in 0..doc_count {
        let key = read_string(&mut reader)?;
        let field_count = checked_count(read_u32(&mut reader)?, 10_000)?;
        let mut fields = Vec::with_capacity(field_count);
        let mut field_stats = BTreeMap::new();
        for _ in 0..field_count {
            let name = read_string(&mut reader)?;
            let text = String::from_utf8(read_bytes(&mut reader)?)
                .map_err(|_| invalid("field text is not UTF-8"))?;
            let token_count = read_u32(&mut reader)?;
            field_stats.insert(name.clone(), FieldStats { token_count });
            fields.push(Field { name, text });
        }
        docs.push(StoredDocument {
            key,
            fields,
            field_stats,
        });
    }
    let term_count = checked_count(read_u32(&mut reader)?, 20_000_000)?;
    let mut postings = BTreeMap::new();
    let mut terms = BTreeSet::new();
    for _ in 0..term_count {
        let field = read_string(&mut reader)?;
        let term = read_string(&mut reader)?;
        let list_count = checked_count(read_u32(&mut reader)?, doc_count)?;
        let mut list = Vec::with_capacity(list_count);
        let mut last_doc = None;
        for _ in 0..list_count {
            let doc = read_u32(&mut reader)?;
            if doc as usize >= doc_count || last_doc.is_some_and(|last| doc <= last) {
                return Err(invalid("posting document ordinals are invalid"));
            }
            last_doc = Some(doc);
            let pos_count = checked_count(read_u32(&mut reader)?, 20_000_000)?;
            let mut positions = Vec::with_capacity(pos_count);
            let mut previous = 0u32;
            for idx in 0..pos_count {
                let raw = read_u32(&mut reader)?;
                let value = if version == 1 || idx == 0 {
                    raw
                } else {
                    previous
                        .checked_add(raw)
                        .ok_or_else(|| invalid("position overflow"))?
                };
                if idx > 0 && value <= previous {
                    return Err(invalid("positions are not strictly increasing"));
                }
                positions.push(value);
                previous = value;
            }
            let offset_count = checked_count(read_u32(&mut reader)?, 20_000_000)?;
            if offset_count != pos_count {
                return Err(invalid("position and offset counts differ"));
            }
            let mut offsets = Vec::with_capacity(offset_count);
            for _ in 0..offset_count {
                let start = read_u32(&mut reader)?;
                let end = read_u32(&mut reader)?;
                if start > end {
                    return Err(invalid("reversed text offset"));
                }
                offsets.push(TextRange { start, end });
            }
            list.push(Posting {
                doc,
                positions,
                offsets,
            });
        }
        let key = PostingKey {
            field: field.clone(),
            term: term.clone(),
        };
        terms.insert((field, term));
        postings.insert(key, list);
    }
    Ok(Segment {
        id,
        format_version: version,
        analyzer_version,
        synonym_version,
        docs,
        postings,
        terms,
    })
}

fn magic_for(version: u16) -> &'static [u8; 8] {
    match version {
        1 => MAGIC_V1,
        3 => MAGIC_V3,
        _ => MAGIC_V2,
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn checked_count(value: u32, max: usize) -> io::Result<usize> {
    let value = value as usize;
    if value > max {
        Err(invalid("declared collection is too large"))
    } else {
        Ok(value)
    }
}
fn write_u16(w: &mut impl Write, v: u16) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn write_u32(w: &mut impl Write, v: u32) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn write_u64(w: &mut impl Write, v: u64) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn read_u16(r: &mut impl Read) -> io::Result<u16> {
    let mut b = [0; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_le_bytes(b))
}
fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}
fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}
fn write_bytes(w: &mut impl Write, v: &[u8]) -> io::Result<()> {
    write_u32(
        w,
        v.len().try_into().map_err(|_| invalid("value too large"))?,
    )?;
    w.write_all(v)
}
fn write_string(w: &mut impl Write, v: &str) -> io::Result<()> {
    write_bytes(w, v.as_bytes())
}
fn read_bytes(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let n = checked_count(read_u32(r)?, 256 * 1024 * 1024)?;
    let mut v = vec![0; n];
    r.read_exact(&mut v)?;
    Ok(v)
}
fn read_string(r: &mut impl Read) -> io::Result<String> {
    String::from_utf8(read_bytes(r)?).map_err(|_| invalid("string is not UTF-8"))
}

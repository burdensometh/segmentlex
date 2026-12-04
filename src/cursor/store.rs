//! Durable cursor registry inside `<index>/cursors/`.
//!
//! Each live cursor has one immutable-id record file `cursors/<id-hex>.cur`.
//! The record is the *lease* that pins a catalog generation's segment files
//! against garbage collection, including across process restarts. The signed
//! token carries the read position; the record carries lifecycle state
//! (generation, absolute expiry, progress). Closing a cursor deletes its
//! record; expiry pruning deletes expired records, after which GC may reclaim
//! the old generation's segment files.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::crypto::{hex, random_bytes};
use crate::model::Generation;

pub const CURSORS_DIR: &str = "cursors";
pub const SECRET_KEY_FILE: &str = "secret.key";
pub const RECORD_SUFFIX: &str = ".cur";
const RECORD_HEADER: &str = "segmentlex-cursor-record-v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordStatus {
    Active,
    Closed,
}

impl RecordStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Closed => "closed",
        }
    }
    fn parse(value: &str) -> io::Result<Self> {
        match value {
            "active" => Ok(Self::Active),
            "closed" => Ok(Self::Closed),
            _ => Err(invalid(&format!("unknown cursor status {value:?}"))),
        }
    }
}

/// Durable lease record. Progress fields are informational; the signed token
/// remains authoritative for the read position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorRecord {
    pub id: [u8; 16],
    pub id_hex: String,
    pub generation: Generation,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub page_size: u64,
    pub delivered: u64,
    pub status: RecordStatus,
    pub query_fingerprint: String,
    pub sort_fingerprint: String,
}

pub fn cursors_dir(root: &Path) -> PathBuf {
    root.join(CURSORS_DIR)
}

pub fn secret_key_path(root: &Path) -> PathBuf {
    cursors_dir(root).join(SECRET_KEY_FILE)
}

pub fn record_path(root: &Path, id_hex: &str) -> PathBuf {
    cursors_dir(root).join(format!("{id_hex}{RECORD_SUFFIX}"))
}

/// Loads the index-local HMAC secret, generating and durably storing a fresh
/// 256-bit key on first use. The key never leaves the index directory.
pub fn load_or_create_secret(root: &Path) -> io::Result<[u8; 32]> {
    let dir = cursors_dir(root);
    fs::create_dir_all(&dir)?;
    let path = secret_key_path(root);
    if let Ok(existing) = fs::read(&path) {
        if existing.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&existing);
            return Ok(key);
        }
        return Err(invalid("cursor secret.key must contain exactly 32 bytes"));
    }
    let mut key = [0u8; 32];
    random_bytes(&mut key);
    let tmp = unique_tmp(&dir, "secret.key");
    write_sync(&tmp, &key)?;
    set_readable_only(&tmp)?;
    fs::rename(&tmp, &path)?;
    sync_directory(&dir)?;
    Ok(key)
}

pub fn write_record(root: &Path, record: &CursorRecord) -> io::Result<()> {
    let dir = cursors_dir(root);
    fs::create_dir_all(&dir)?;
    let body = encode_record(record);
    let final_path = record_path(root, &record.id_hex);
    // Unique temp name per write so concurrent advances of one cursor id
    // (e.g. two processes replaying the same token) never share a temp file.
    let tmp = unique_tmp(&dir, &format!("{}.cur", record.id_hex));
    write_sync(&tmp, body.as_bytes())?;
    fs::rename(&tmp, &final_path)?;
    sync_directory(&dir)?;
    Ok(())
}

pub fn read_record(root: &Path, id_hex: &str) -> io::Result<CursorRecord> {
    let path = record_path(root, id_hex);
    let body = fs::read_to_string(&path)?;
    decode_record(&body)
}

/// Deletes a record. Missing records are treated as success so close is
/// idempotent and expiry pruning can race with close.
pub fn delete_record(root: &Path, id_hex: &str) -> io::Result<()> {
    match fs::remove_file(record_path(root, id_hex)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Lists all parseable cursor records. Unparseable files are skipped (they
/// cannot name a generation to protect); callers needing strictness use
/// [`read_record`] with the id from a verified token.
pub fn list_records(root: &Path) -> io::Result<Vec<CursorRecord>> {
    let dir = cursors_dir(root);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut records = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(RECORD_SUFFIX) {
            continue;
        }
        let body = fs::read_to_string(entry.path())?;
        match decode_record(&body) {
            Ok(record) => records.push(record),
            Err(_) => continue,
        }
    }
    Ok(records)
}

/// Returns the currently valid (non-expired, active) leases and removes expired
/// record files as a side effect. This is the set of generations garbage
/// collection must protect.
pub fn active_leases(root: &Path, now_ms: u64) -> io::Result<Vec<CursorRecord>> {
    let mut active = Vec::new();
    for record in list_records(root)? {
        if record.status != RecordStatus::Active || now_ms >= record.expires_at_ms {
            let _ = delete_record(root, &record.id_hex);
            continue;
        }
        active.push(record);
    }
    Ok(active)
}

/// Removes every expired cursor record and returns the number removed.
pub fn prune_expired(root: &Path, now_ms: u64) -> io::Result<usize> {
    let before = list_records(root)?.len();
    active_leases(root, now_ms)?;
    let after = list_records(root)?.len();
    Ok(before.saturating_sub(after))
}

fn encode_record(r: &CursorRecord) -> String {
    let mut out = String::new();
    out.push_str(RECORD_HEADER);
    out.push('\n');
    out.push_str(&format!("id\t{}\n", r.id_hex));
    out.push_str(&format!("generation\t{}\n", r.generation));
    out.push_str(&format!("created_at_ms\t{}\n", r.created_at_ms));
    out.push_str(&format!("expires_at_ms\t{}\n", r.expires_at_ms));
    out.push_str(&format!("page_size\t{}\n", r.page_size));
    out.push_str(&format!("delivered\t{}\n", r.delivered));
    out.push_str(&format!("status\t{}\n", r.status.as_str()));
    out.push_str(&format!("query\t{}\n", r.query_fingerprint));
    out.push_str(&format!("sort\t{}\n", r.sort_fingerprint));
    out
}

fn decode_record(body: &str) -> io::Result<CursorRecord> {
    let mut lines = body.lines();
    if lines.next() != Some(RECORD_HEADER) {
        return Err(invalid("unknown cursor record header"));
    }
    let mut fields: BTreeMap<&str, &str> = BTreeMap::new();
    for line in lines {
        let mut parts = line.split('\t');
        let key = parts
            .next()
            .ok_or_else(|| invalid("cursor record line without key"))?;
        let value = parts
            .next()
            .ok_or_else(|| invalid("cursor record line without value"))?;
        if parts.next().is_some() {
            return Err(invalid("cursor record line has too many fields"));
        }
        if !fields.insert(key, value).is_none() {
            return Err(invalid(format!("duplicate cursor record field {key}")));
        }
    }
    let id_hex = need(&fields, "id")?;
    let id_bytes = unhex(id_hex)?;
    if id_bytes.len() != 16 {
        return Err(invalid("cursor id must be 16 bytes (32 hex chars)"));
    }
    let mut id = [0u8; 16];
    id.copy_from_slice(&id_bytes);
    Ok(CursorRecord {
        id,
        id_hex: id_hex.to_owned(),
        generation: parse_field(&fields, "generation")?,
        created_at_ms: parse_field(&fields, "created_at_ms")?,
        expires_at_ms: parse_field(&fields, "expires_at_ms")?,
        page_size: parse_field(&fields, "page_size")?,
        delivered: parse_field(&fields, "delivered")?,
        status: RecordStatus::parse(need(&fields, "status")?)?,
        query_fingerprint: need(&fields, "query")?.to_owned(),
        sort_fingerprint: need(&fields, "sort")?.to_owned(),
    })
}

fn need<'a>(fields: &'a BTreeMap<&str, &'a str>, key: &str) -> io::Result<&'a str> {
    fields
        .get(key)
        .copied()
        .ok_or_else(|| invalid(format!("missing cursor record field {key}")))
}

fn parse_field<T: std::str::FromStr>(fields: &BTreeMap<&str, &str>, key: &str) -> io::Result<T> {
    need(fields, key)?
        .parse()
        .map_err(|_| invalid(format!("invalid cursor record number for {key}")))
}

fn unhex(value: &str) -> io::Result<Vec<u8>> {
    if value.len() % 2 != 0 {
        return Err(invalid("invalid hex in cursor record"));
    }
    (0..value.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&value[i..i + 2], 16)
                .map_err(|_| invalid("invalid hex in cursor record"))
        })
        .collect()
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn write_sync(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Builds a fresh, collision-resistant temporary path in `dir` for an atomic
/// rename. The random suffix avoids two writers sharing one temp file.
fn unique_tmp(dir: &Path, prefix: &str) -> PathBuf {
    let mut suffix = [0u8; 8];
    random_bytes(&mut suffix);
    dir.join(format!("{prefix}.{}.tmp", hex(&suffix)))
}

#[cfg(unix)]
fn set_readable_only(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o600);
    fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
fn set_readable_only(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Generates a fresh cursor id and its hex representation.
pub fn new_cursor_id() -> ([u8; 16], String) {
    let mut id = [0u8; 16];
    random_bytes(&mut id);
    let id_hex = hex(&id);
    (id, id_hex)
}

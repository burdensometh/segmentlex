use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use segmentlex::{Catalog, Document, DocumentBatch, Field, IndexWriter};

static NEXT: AtomicU64 = AtomicU64::new(1);

pub struct TempIndex {
    pub path: PathBuf,
}
impl TempIndex {
    pub fn new(label: &str) -> Self {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("segmentlex-{label}-{}-{id}", std::process::id()));
        if path.exists() {
            std::fs::remove_dir_all(&path).unwrap();
        }
        Self { path }
    }
}
impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn doc(key: &str, title: &str, body: &str) -> Document {
    Document::new(
        key,
        vec![Field::new("title", title), Field::new("body", body)],
    )
}
#[allow(dead_code)]
pub fn populated(label: &str) -> (TempIndex, Catalog) {
    let temp = TempIndex::new(label);
    let catalog = Catalog::create(&temp.path).unwrap();
    let writer = IndexWriter::new(catalog.clone());
    let mut first = DocumentBatch::new();
    first.push(doc("a", "Rust search", "quick brown fox builds an index"));
    first.push(doc(
        "b",
        "Phrase query",
        "quick red fox checks exact positions",
    ));
    writer.commit(first).unwrap();
    let mut second = DocumentBatch::new();
    second.push(doc(
        "c",
        "Segment merge",
        "brown fox remains stable after merge",
    ));
    second.push(doc("d", "Unicode café", "数据库 café search"));
    writer.commit(second).unwrap();
    (temp, catalog)
}

/// Keys currently live in a snapshot, in sorted order.
#[allow(dead_code)]
pub fn live_keys(catalog: &Catalog) -> Vec<String> {
    catalog
        .snapshot()
        .live_documents()
        .map(|(_, _, doc)| doc.key.clone())
        .collect()
}

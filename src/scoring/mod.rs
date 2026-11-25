use std::collections::BTreeMap;

use crate::catalog::Snapshot;
use crate::model::StoredDocument;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bm25 {
    pub k1: f64,
    pub b: f64,
}

impl Default for Bm25 {
    fn default() -> Self {
        Self { k1: 1.2, b: 0.75 }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CorpusStats {
    pub live_docs: usize,
    pub field_lengths: BTreeMap<String, u64>,
    pub field_docs: BTreeMap<String, usize>,
}

impl CorpusStats {
    pub fn from_snapshot(snapshot: &Snapshot) -> Self {
        let mut stats = Self::default();
        for (_, _, doc) in snapshot.live_documents() {
            stats.live_docs += 1;
            for (field, value) in &doc.field_stats {
                *stats.field_lengths.entry(field.clone()).or_default() += value.token_count as u64;
                *stats.field_docs.entry(field.clone()).or_default() += 1;
            }
        }
        stats
    }

    pub fn average_length(&self, field: &str) -> f64 {
        let docs = self.field_docs.get(field).copied().unwrap_or(0);
        if docs == 0 {
            1.0
        } else {
            self.field_lengths.get(field).copied().unwrap_or(0) as f64 / docs as f64
        }
    }
}

impl Bm25 {
    pub fn score(
        &self,
        stats: &CorpusStats,
        doc: &StoredDocument,
        field: &str,
        frequency: u32,
        document_frequency: usize,
        boost: f64,
    ) -> f64 {
        if frequency == 0 || stats.live_docs == 0 {
            return 0.0;
        }
        let n = stats.live_docs as f64;
        let df = document_frequency.min(stats.live_docs) as f64;
        let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
        let length = doc
            .field_stats
            .get(field)
            .map(|s| s.token_count)
            .unwrap_or(0) as f64;
        let avg = stats.average_length(field).max(1.0);
        let tf = frequency as f64;
        let denominator = tf + self.k1 * (1.0 - self.b + self.b * length / avg);
        boost * idf * (tf * (self.k1 + 1.0) / denominator)
    }
}

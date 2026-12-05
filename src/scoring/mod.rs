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

    /// Verifiable upper bound on every [`Bm25::score`] call inside one block.
    ///
    /// The bound is derived from the same formula as the exact score, only
    /// substituting extremal block statistics for the per-document values:
    ///
    /// * `max_frequency` / `min_frequency` cover term-frequency saturation.
    ///   The saturation factor `tf*(k1+1)/(tf+k1*norm)` is increasing in
    ///   `tf`, so a non-negative boost is dominated by the block maximum.
    ///   A negative boost negates the contribution, whose supremum is reached
    ///   at the smallest TF (the most negative value is excluded).
    /// * `min_field_length` / `max_field_length` cover length normalization.
    ///   The norm `1-b+b*length/avg` is increasing in length. A non-negative
    ///   boost wants the smallest norm; a negative boost wants the largest
    ///   norm (closest to zero).
    /// * `boost` and the inverse document frequency are query/snapshot level
    ///   constants shared by every document, so they carry through unchanged.
    ///
    /// Callers pass the same `document_frequency` used by the exact score.
    /// A small floating-point margin is added so the bound cannot be violated
    /// by rounding when the extremal document is evaluated exactly.
    pub fn upper_bound(
        &self,
        stats: &CorpusStats,
        field: &str,
        min_frequency: u32,
        max_frequency: u32,
        min_field_length: u32,
        max_field_length: u32,
        document_frequency: usize,
        boost: f64,
    ) -> f64 {
        if max_frequency == 0 || stats.live_docs == 0 {
            return 0.0;
        }
        let n = stats.live_docs as f64;
        let df = document_frequency.min(stats.live_docs) as f64;
        let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
        let avg = stats.average_length(field).max(1.0);
        let (tf, extremal_length) = if boost >= 0.0 {
            (max_frequency, min_field_length)
        } else {
            (min_frequency, max_field_length)
        };
        let tf = tf as f64;
        let denominator = tf + self.k1 * (1.0 - self.b + self.b * extremal_length as f64 / avg);
        let bound = boost * idf * (tf * (self.k1 + 1.0) / denominator);
        // Rounding margin: proportional for large scores, absolute for tiny ones.
        bound + f64::EPSILON * bound.abs() + 1e-12
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Field, FieldStats};

    fn doc_with_length(field: &str, length: u32) -> StoredDocument {
        let mut field_stats = BTreeMap::new();
        field_stats.insert(
            field.to_owned(),
            FieldStats {
                token_count: length,
            },
        );
        StoredDocument {
            key: "d".into(),
            fields: vec![Field::new(field, "x")],
            field_stats,
        }
    }

    #[test]
    fn upper_bound_dominates_every_document_score() {
        let bm25 = Bm25::default();
        let mut stats = CorpusStats::default();
        stats.live_docs = 100;
        stats.field_lengths.insert("body".into(), 5_000);
        stats.field_docs.insert("body".into(), 100);
        let df = 10;
        for &boost in &[1.0f64, 2.5, -1.0, -3.25, 0.0] {
            for tf in 1u32..=12 {
                for length in [1u32, 7, 40, 250, 900] {
                    let doc = doc_with_length("body", length);
                    let exact = bm25.score(&stats, &doc, "body", tf, df, boost);
                    let bound = bm25.upper_bound(&stats, "body", 1, 12, 1, 900, df, boost);
                    assert!(
                        bound >= exact,
                        "bound {bound} below exact {exact} (tf={tf}, len={length}, boost={boost})"
                    );
                }
            }
        }
    }

    #[test]
    fn upper_bound_is_tight_at_the_extremal_document() {
        let bm25 = Bm25::default();
        let mut stats = CorpusStats::default();
        stats.live_docs = 50;
        stats.field_lengths.insert("body".into(), 1_000);
        stats.field_docs.insert("body".into(), 50);
        let doc = doc_with_length("body", 30);
        let exact = bm25.score(&stats, &doc, "body", 4, 8, 1.0);
        let bound = bm25.upper_bound(&stats, "body", 4, 4, 30, 30, 8, 1.0);
        // Same extremal inputs: the margin is the only difference.
        assert!(bound >= exact);
        assert!(bound - exact < 1e-9);

        let negative_exact = bm25.score(&stats, &doc, "body", 4, 8, -2.0);
        let negative_bound = bm25.upper_bound(&stats, "body", 4, 4, 30, 30, 8, -2.0);
        assert!(negative_bound >= negative_exact);
        assert!(negative_bound - negative_exact < 1e-9);
    }

    #[test]
    fn empty_inputs_bound_to_zero() {
        let bm25 = Bm25::default();
        let stats = CorpusStats::default();
        assert_eq!(bm25.upper_bound(&stats, "body", 1, 5, 1, 10, 3, 1.0), 0.0);
        let live = {
            let mut s = CorpusStats::default();
            s.live_docs = 10;
            s
        };
        assert_eq!(bm25.upper_bound(&live, "body", 0, 0, 1, 10, 3, 1.0), 0.0);
    }
}

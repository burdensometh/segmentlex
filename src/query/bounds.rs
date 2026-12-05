//! Block-level score upper bounds and candidate masks for boolean queries.
//!
//! A [`BoundTree`] is built per segment from the immutable block-max component
//! index and the *current* snapshot statistics. For every ordinal block it
//! produces:
//!
//! * `upper` — a verifiable upper bound on the exact BM25 score of every
//!   document the query can match inside the block;
//! * `present` — whether the query can match at least one document ordinal in
//!   the block, independent of score (zero-score matches must stay reachable).
//!
//! Composition mirrors query semantics:
//!
//! * term leaves sum per-field/per-term bounds over prefix expansions;
//! * phrase leaves sum the bounds of every phrase term on every candidate
//!   field (a conservative bound: positional phrase checks can only remove
//!   matches, never add score);
//! * AND intersects block presence and sums child bounds (a surviving
//!   document carries every child's score parts);
//! * OR unions block presence and sums child bounds (the block supremum is
//!   the sum of each child's supremum);
//! * NOT and match-all queries contribute no score but mark every block
//!   present, so they can never prune a candidate.
//!
//! All query-time inputs (live document count, global document frequency,
//! average field length, boost) come from the active snapshot, so tombstones
//! and mixed-segment statistics cannot make a bound optimistic.

use std::collections::{BTreeSet, HashMap};

use crate::analysis::Analyzer;
use crate::catalog::Snapshot;
use crate::postings::{BlockMaxIndex, PostingKey, Segment};
use crate::query::Expr;
use crate::scoring::{Bm25, CorpusStats};

/// Upper bound and candidate mask of one ordinal block.
#[derive(Clone, Debug)]
pub struct BlockSummary {
    pub upper: f64,
    pub present: bool,
    /// Smallest stable document key among the live documents in the block.
    /// The pruning decision must reproduce the full (score, key) ranking
    /// order, so a block whose bound only ties the current K-th score can
    /// still displace it through a smaller key.
    pub min_key: Option<String>,
}

impl BlockSummary {
    fn absent() -> Self {
        Self {
            upper: 0.0,
            present: false,
            min_key: None,
        }
    }
}

/// Per-segment bound tree of a parsed query.
pub struct BoundTree {
    summaries: Vec<BlockSummary>,
    pub block_count: usize,
}

#[derive(Clone)]
struct TermLeaf {
    field: String,
    term: String,
    boost: f64,
}

#[derive(Clone)]
struct PhraseLeaf {
    field: String,
    terms: Vec<String>,
    boost: f64,
}

enum Node {
    /// Match-all (`Expr::All`): every block, no score.
    All,
    /// Negated subtree: every block, no score.
    Not,
    Term {
        leaves: Vec<TermLeaf>,
    },
    Phrase {
        leaves: Vec<PhraseLeaf>,
    },
    And(Vec<Node>),
    Or(Vec<Node>),
}

struct BoundContext<'a> {
    snapshot: &'a Snapshot,
    segment: &'a Segment,
    block_max: &'a BlockMaxIndex,
    stats: &'a CorpusStats,
    bm25: &'a Bm25,
    analyzer: &'a Analyzer,
    /// Memoized global document frequencies. The same field/term appears in
    /// every block summary, so scanning all segments per block would multiply
    /// this cost by the block count; the cache makes it a one-time lookup.
    df_cache: std::cell::RefCell<HashMap<(String, String), usize>>,
}

impl<'a> BoundContext<'a> {
    fn document_frequency(&self, field: &str, term: &str) -> usize {
        let key = (field.to_owned(), term.to_owned());
        if let Some(cached) = self.df_cache.borrow().get(&key) {
            return *cached;
        }
        let value = super::global_df(self.snapshot, Some(field), term);
        self.df_cache.borrow_mut().insert(key, value);
        value
    }
}

impl BoundTree {
    pub fn build(
        snapshot: &Snapshot,
        segment: &Segment,
        expr: &Expr,
        stats: &CorpusStats,
        bm25: &Bm25,
        analyzer: &Analyzer,
    ) -> Self {
        let context = BoundContext {
            snapshot,
            segment,
            block_max: segment.block_max.as_ref(),
            stats,
            bm25,
            analyzer,
            df_cache: std::cell::RefCell::new(HashMap::new()),
        };
        let block_count = segment.block_max.block_count;
        let root = Node::build(&context, expr);
        let mut summaries = root.summarize(&context);
        // Attach the smallest live key of each block. Presence only depends
        // on query structure, while the tie-breaking key depends on the
        // current snapshot's live view; deleted keys are excluded here so
        // tombstones can never distort the pruning decision.
        for (block, summary) in summaries.iter_mut().enumerate() {
            if !summary.present {
                continue;
            }
            let start = block as u32 * segment.block_max.block_size;
            let end = (start + segment.block_max.block_size).min(segment.docs.len() as u32);
            summary.min_key = (start..end)
                .filter_map(|ordinal| segment.document(ordinal))
                .filter(|doc| snapshot.is_live(&doc.key))
                .map(|doc| doc.key.clone())
                .min();
            // A block whose live documents were all deleted cannot match.
            if summary.min_key.is_none() {
                summary.present = false;
                summary.upper = 0.0;
            }
        }
        Self {
            summaries,
            block_count,
        }
    }

    /// Summaries indexed by ordinal block.
    pub fn summaries(&self) -> &[BlockSummary] {
        &self.summaries
    }
}

impl Node {
    fn build(context: &BoundContext<'_>, expr: &Expr) -> Self {
        match expr {
            Expr::All => Node::All,
            Expr::Not(_) => Node::Not,
            Expr::Term {
                field,
                term,
                prefix,
                boost,
            } => {
                let normalized = context.analyzer.normalize_term(term);
                let leaves =
                    select_term_keys(context.segment, field.as_deref(), &normalized, *prefix)
                        .into_iter()
                        .map(|key| TermLeaf {
                            field: key.field,
                            term: key.term,
                            boost: *boost,
                        })
                        .collect();
                Node::Term { leaves }
            }
            Expr::Phrase {
                field,
                terms,
                boost,
                ..
            } => {
                let normalized: Vec<String> = terms
                    .iter()
                    .map(|term| context.analyzer.normalize_term(term))
                    .collect();
                let fields: BTreeSet<String> = context
                    .segment
                    .terms
                    .iter()
                    .filter(|(_, term)| term == &normalized[0])
                    .filter(|(candidate, _)| {
                        field
                            .as_deref()
                            .map(|wanted| wanted == candidate)
                            .unwrap_or(true)
                    })
                    .map(|(candidate, _)| candidate.clone())
                    .collect();
                let leaves = fields
                    .into_iter()
                    .map(|candidate| PhraseLeaf {
                        field: candidate,
                        terms: normalized.clone(),
                        boost: *boost,
                    })
                    .collect();
                Node::Phrase { leaves }
            }
            Expr::And(children) => Node::And(
                children
                    .iter()
                    .map(|child| Node::build(context, child))
                    .collect(),
            ),
            Expr::Or(children) => Node::Or(
                children
                    .iter()
                    .map(|child| Node::build(context, child))
                    .collect(),
            ),
        }
    }

    fn summarize(&self, context: &BoundContext<'_>) -> Vec<BlockSummary> {
        match self {
            Node::All | Node::Not => (0..context.block_max.block_count)
                .map(|_| BlockSummary {
                    upper: 0.0,
                    present: true,
                    min_key: None,
                })
                .collect(),
            Node::Term { leaves } => (0..context.block_max.block_count)
                .map(|block| {
                    let mut present = false;
                    let mut upper = 0.0f64;
                    for leaf in leaves {
                        let summary = leaf.block_summary(context, block);
                        if summary.present {
                            present = true;
                            upper += summary.upper;
                        }
                    }
                    BlockSummary {
                        upper,
                        present,
                        min_key: None,
                    }
                })
                .collect(),
            Node::Phrase { leaves } => (0..context.block_max.block_count)
                .map(|block| {
                    let mut present = false;
                    let mut upper = 0.0f64;
                    for leaf in leaves {
                        let summary = leaf.block_summary(context, block);
                        if summary.present {
                            present = true;
                            upper += summary.upper;
                        }
                    }
                    BlockSummary {
                        upper,
                        present,
                        min_key: None,
                    }
                })
                .collect(),
            Node::And(children) => combine(children, context, true),
            Node::Or(children) => combine(children, context, false),
        }
    }
}

/// Shared reduction for boolean nodes. AND intersects block presence; OR
/// unions it. Both sum child upper bounds, which remains valid under either
/// connective: an AND survivor carries all child score parts, while an OR
/// block supremum is bounded by the sum of the child suprema.
fn combine(children: &[Node], context: &BoundContext<'_>, intersect: bool) -> Vec<BlockSummary> {
    let block_count = context.block_max.block_count;
    let child_summaries: Vec<Vec<BlockSummary>> = children
        .iter()
        .map(|child| child.summarize(context))
        .collect();
    (0..block_count)
        .map(|block| {
            let mut upper = 0.0f64;
            let mut present = intersect;
            for summaries in &child_summaries {
                let summary = &summaries[block];
                upper += summary.upper;
                if intersect {
                    present &= summary.present;
                } else {
                    present |= summary.present;
                }
            }
            BlockSummary {
                upper,
                present,
                min_key: None,
            }
        })
        .collect()
}

impl TermLeaf {
    fn block_summary(&self, context: &BoundContext<'_>, block: usize) -> BlockSummary {
        let key = PostingKey {
            field: self.field.clone(),
            term: self.term.clone(),
        };
        let components = context.block_max.components(&key, block);
        if components.max_frequency == 0 {
            return BlockSummary::absent();
        }
        let document_frequency = context.document_frequency(&self.field, &self.term);
        let upper = context.bm25.upper_bound(
            context.stats,
            &self.field,
            components.min_frequency,
            components.max_frequency,
            components.min_field_length,
            components.max_field_length,
            document_frequency,
            self.boost,
        );
        BlockSummary {
            upper,
            present: true,
            min_key: None,
        }
    }
}

impl PhraseLeaf {
    fn block_summary(&self, context: &BoundContext<'_>, block: usize) -> BlockSummary {
        let mut present = false;
        let mut upper = 0.0f64;
        for term in &self.terms {
            let key = PostingKey {
                field: self.field.clone(),
                term: term.clone(),
            };
            let components = context.block_max.components(&key, block);
            if components.max_frequency == 0 {
                // Every phrase term must have a posting in the block, so a
                // single missing list makes a phrase match impossible here.
                return BlockSummary::absent();
            }
            present = true;
            let document_frequency = context.document_frequency(&self.field, term);
            upper += context.bm25.upper_bound(
                context.stats,
                &self.field,
                components.min_frequency,
                components.max_frequency,
                components.min_field_length,
                components.max_field_length,
                document_frequency,
                self.boost,
            );
        }
        BlockSummary {
            upper,
            present,
            min_key: None,
        }
    }
}

/// Same field/term expansion as the exact term evaluator, so the bound tree
/// covers exactly the posting lists that may produce score parts.
pub(crate) fn select_term_keys(
    segment: &Segment,
    field: Option<&str>,
    term: &str,
    prefix: bool,
) -> Vec<PostingKey> {
    let mut selected: Vec<PostingKey> = if prefix {
        segment.terms_with_prefix(field, term, usize::MAX)
    } else {
        segment
            .terms
            .iter()
            .filter(|(candidate, actual)| {
                actual == term && field.map(|wanted| wanted == candidate).unwrap_or(true)
            })
            .map(|(candidate, actual)| PostingKey {
                field: candidate.clone(),
                term: actual.clone(),
            })
            .collect()
    };
    selected.sort();
    selected.dedup();
    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::Analyzer;
    use crate::model::{Document, Field};
    use crate::postings::BLOCK_SIZE;
    use crate::scoring::Bm25;

    fn segment_with_deep_tail() -> Segment {
        let analyzer = Analyzer::v2();
        let docs = (0..(BLOCK_SIZE * 4 + 5))
            .map(|i| {
                let body = if i % 7 == 0 {
                    format!(
                        "needle {} common common common {}",
                        "needle ".repeat((i % 3) as usize),
                        "tail ".repeat(i as usize % 6)
                    )
                } else {
                    format!(
                        "common word {} plain regular",
                        "common ".repeat(i as usize % 8)
                    )
                };
                Document::new(
                    format!("d{i:03}"),
                    vec![
                        Field::new("title", format!("note {i}")),
                        Field::new("body", body),
                    ],
                )
            })
            .collect();
        Segment::build(1, docs, &analyzer).unwrap()
    }

    fn corpus_stats(segment: &Segment) -> CorpusStats {
        let mut stats = CorpusStats::default();
        stats.live_docs = segment.docs.len();
        for doc in &segment.docs {
            for (name, field_stats) in &doc.field_stats {
                *stats.field_lengths.entry(name.clone()).or_default() +=
                    field_stats.token_count as u64;
                *stats.field_docs.entry(name.clone()).or_default() += 1;
            }
        }
        stats
    }

    /// The core safety invariant: for every posting list and every block,
    /// the bound assembled from block components dominates the exact BM25
    /// score of every posting actually inside that block.
    #[test]
    fn block_bound_dominates_every_exact_score_in_the_block() {
        let segment = segment_with_deep_tail();
        let stats = corpus_stats(&segment);
        let bm25 = Bm25::default();
        for (key, list) in &segment.postings {
            let df = list.len();
            for block in 0..segment.block_max.block_count {
                let components = segment.block_max.components(key, block);
                if components.max_frequency == 0 {
                    continue;
                }
                let upper = bm25.upper_bound(
                    &stats,
                    &key.field,
                    components.min_frequency,
                    components.max_frequency,
                    components.min_field_length,
                    components.max_field_length,
                    df,
                    1.0,
                );
                for posting in list {
                    if segment.block_max.block_of(posting.doc) != block {
                        continue;
                    }
                    let doc = segment.document(posting.doc).unwrap();
                    let exact = bm25.score(&stats, doc, &key.field, posting.frequency(), df, 1.0);
                    assert!(
                        upper >= exact,
                        "bound {upper} below exact {exact} for {}:{} block {block}",
                        key.field,
                        key.term
                    );
                }
            }
        }
    }

    /// Negative boosts invert extremum selection; the bound must still hold.
    #[test]
    fn block_bound_holds_for_negative_boost() {
        let segment = segment_with_deep_tail();
        let stats = corpus_stats(&segment);
        let bm25 = Bm25::default();
        let key = segment
            .postings
            .keys()
            .find(|key| key.term == "common")
            .unwrap()
            .clone();
        let list = &segment.postings[&key];
        let df = list.len();
        for block in 0..segment.block_max.block_count {
            let components = segment.block_max.components(&key, block);
            if components.max_frequency == 0 {
                continue;
            }
            let upper = bm25.upper_bound(
                &stats,
                &key.field,
                components.min_frequency,
                components.max_frequency,
                components.min_field_length,
                components.max_field_length,
                df,
                -2.0,
            );
            for posting in list {
                if segment.block_max.block_of(posting.doc) != block {
                    continue;
                }
                let doc = segment.document(posting.doc).unwrap();
                let exact = bm25.score(&stats, doc, &key.field, posting.frequency(), df, -2.0);
                assert!(upper >= exact, "negative-boost bound violated");
            }
        }
    }

    #[test]
    fn select_term_keys_matches_segment_dictionary() {
        let segment = segment_with_deep_tail();
        let exact = select_term_keys(&segment, None, "needle", false);
        assert!(!exact.is_empty());
        assert!(exact.iter().all(|key| key.term == "needle"));
        let prefix = select_term_keys(&segment, None, "nee", true);
        assert!(prefix.iter().all(|key| key.term.starts_with("nee")));
        assert!(prefix.len() >= exact.len());
        let field_scoped = select_term_keys(&segment, Some("body"), "common", false);
        assert!(field_scoped.iter().all(|key| key.field == "body"));
    }
}

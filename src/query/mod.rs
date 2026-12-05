mod bounds;
mod parser;
pub mod reference;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::analysis::Analyzer;
use crate::catalog::Snapshot;
use crate::model::{Highlight, SearchHit, StoredDocument, TextRange};
use crate::postings::{Posting, Segment};
use crate::scoring::{Bm25, CorpusStats};
pub use bounds::BoundTree;
pub use parser::{ParseError, QueryParser};

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Term {
        field: Option<String>,
        term: String,
        prefix: bool,
        boost: f64,
    },
    Phrase {
        field: Option<String>,
        terms: Vec<String>,
        slop: u32,
        boost: f64,
    },
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    All,
}

impl Expr {
    pub fn term(value: impl Into<String>) -> Self {
        Self::Term {
            field: None,
            term: value.into(),
            prefix: false,
            boost: 1.0,
        }
    }
    pub fn field_term(field: impl Into<String>, value: impl Into<String>) -> Self {
        Self::Term {
            field: Some(field.into()),
            term: value.into(),
            prefix: false,
            boost: 1.0,
        }
    }
    pub fn phrase(field: Option<String>, terms: Vec<String>) -> Self {
        Self::Phrase {
            field,
            terms,
            slop: 0,
            boost: 1.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchOptions {
    pub limit: usize,
    pub offset: usize,
    pub prefix_limit: usize,
    pub highlight_context: usize,
    pub bm25: Bm25,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            limit: 10,
            offset: 0,
            prefix_limit: 128,
            highlight_context: 24,
            bm25: Bm25::default(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct MatchEvidence {
    score_parts: Vec<ScorePart>,
    ranges: BTreeMap<String, Vec<TextRange>>,
    terms: BTreeMap<String, u32>,
}

#[derive(Clone, Debug)]
struct ScorePart {
    field: String,
    term: String,
    frequency: u32,
    document_frequency: usize,
    boost: f64,
}

type LocalDoc = u32;

/// Instrumentation of one search, exposing how many documents survived block
/// pruning and were scored with the full BM25 formula.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SearchProfile {
    /// All ordinal blocks across the searched segments.
    pub total_blocks: usize,
    /// Blocks without any query match (masked out by the bound tree).
    pub blocks_unreachable: usize,
    /// Blocks whose upper bound could not beat the current top-K threshold.
    pub blocks_pruned: usize,
    /// Blocks that survived pruning and were fully evaluated.
    pub blocks_scored: usize,
    /// Live candidate documents reachable by the query across all segments.
    pub candidates: usize,
    /// Documents fully evaluated (exact score parts, highlights, terms).
    pub fully_scored: usize,
}

/// Ranking order used both by the top-K heap and the final sort: score
/// descending, then the stable document key ascending.
fn ranked_before(left: &SearchHit, right: &SearchHit) -> std::cmp::Ordering {
    right
        .score
        .total_cmp(&left.score)
        .then_with(|| left.key.cmp(&right.key))
}

pub fn execute(snapshot: &Snapshot, expr: &Expr, options: &SearchOptions) -> Vec<SearchHit> {
    execute_profiled(snapshot, expr, options).0
}

/// Block-max WAND style execution.
///
/// Each segment's ordinal blocks carry a verifiable score upper bound built
/// by [`BoundTree`]. Blocks are processed from the largest bound downward so
/// the global top-K heap reaches a strong threshold quickly; whenever the
/// remaining blocks cannot beat the current K-th hit (including the stable
/// document-key tie breaker), they are skipped without any full scoring.
pub fn execute_profiled(
    snapshot: &Snapshot,
    expr: &Expr,
    options: &SearchOptions,
) -> (Vec<SearchHit>, SearchProfile) {
    let stats = CorpusStats::from_snapshot(snapshot);
    let analyzer = Analyzer::v2();
    let capacity = options
        .limit
        .saturating_add(options.offset)
        .min(usize::MAX / 2);
    // BinaryHeap is a max-heap; HeapEntry::Ord makes the worst-ranked hit
    // (lowest score, or largest key on a tie) its greatest element, so peek
    // always returns the current K-th hit.
    let mut heap: std::collections::BinaryHeap<HeapEntry> = std::collections::BinaryHeap::new();
    let mut profile = SearchProfile::default();

    for segment in snapshot.segments() {
        let tree = BoundTree::build(snapshot, segment, expr, &stats, &options.bm25, &analyzer);
        let summaries = tree.summaries();
        profile.total_blocks += tree.block_count;

        // Block order: upper bound descending, block ordinal ascending as a
        // deterministic tie breaker. Reordering blocks cannot change results
        // because the heap keeps the globally best hits regardless of order.
        let mut order: Vec<usize> = (0..tree.block_count)
            .filter(|block| summaries[*block].present)
            .collect();
        profile.blocks_unreachable += tree.block_count - order.len();
        order.sort_by(|left, right| {
            summaries[*right]
                .upper
                .total_cmp(&summaries[*left].upper)
                .then(left.cmp(right))
        });

        for block in order {
            let summary = &summaries[block];
            if let Some(worst) = heap.peek() {
                if heap.len() >= capacity
                    && !can_displace(summary.upper, summary.min_key.as_deref(), worst)
                {
                    profile.blocks_pruned += 1;
                    continue;
                }
            }
            profile.blocks_scored += 1;
            let allowed = block_ordinals(segment, block);
            let matches =
                evaluate_segment(snapshot, segment, expr, options, &analyzer, Some(&allowed));
            for (ordinal, evidence) in matches {
                let Some(doc) = segment.document(ordinal) else {
                    continue;
                };
                if !snapshot.is_live(&doc.key) {
                    continue;
                }
                profile.candidates += 1;
                let score = evidence
                    .score_parts
                    .iter()
                    .map(|part| {
                        options.bm25.score(
                            &stats,
                            doc,
                            &part.field,
                            part.frequency,
                            part.document_frequency,
                            part.boost,
                        )
                    })
                    .sum();
                profile.fully_scored += 1;
                let hit = SearchHit {
                    key: doc.key.clone(),
                    score,
                    highlights: render_highlights(doc, &evidence.ranges, options.highlight_context),
                    matched_terms: evidence.terms,
                };
                push_hit(&mut heap, HeapEntry { hit }, capacity);
            }
        }
    }

    let mut hits: Vec<SearchHit> = heap.into_iter().map(|entry| entry.hit).collect();
    hits.sort_by(ranked_before);
    let hits = hits
        .into_iter()
        .skip(options.offset)
        .take(options.limit)
        .collect();
    (hits, profile)
}

/// Pruning predicate that mirrors [`ranked_before`]: a block survives only if
/// its best possible hit — `(block_upper, block_min_key)` — could strictly
/// outrank the current worst retained hit. A present block always carries a
/// live minimum key. Equal scores with an equal-or-larger key cannot displace
/// the incumbent; an equal score with a smaller key still could, so the block
/// must be evaluated.
fn can_displace(block_upper: f64, block_min_key: Option<&str>, worst: &HeapEntry) -> bool {
    let Some(block_min_key) = block_min_key else {
        return false;
    };
    match block_upper.total_cmp(&worst.hit.score) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => block_min_key < worst.hit.key.as_str(),
    }
}

fn push_hit(heap: &mut std::collections::BinaryHeap<HeapEntry>, entry: HeapEntry, capacity: usize) {
    if capacity == 0 {
        return;
    }
    if heap.len() < capacity {
        heap.push(entry);
    } else if let Some(worst) = heap.peek() {
        if ranked_before(&entry.hit, &worst.hit).is_lt() {
            heap.pop();
            heap.push(entry);
        }
    }
}

/// Wrapper that makes `BinaryHeap` pop the *worst* ranked hit first.
#[derive(Clone, Debug)]
struct HeapEntry {
    hit: SearchHit,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        ranked_before(&self.hit, &other.hit) == std::cmp::Ordering::Equal
    }
}
impl Eq for HeapEntry {}
impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // `ranked_before` already returns Greater for the worse-ranked hit,
        // so using it directly makes that hit the max-heap's greatest element
        // and therefore the `peek`/`pop` target.
        ranked_before(&self.hit, &other.hit)
    }
}
impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn block_ordinals(segment: &Segment, block: usize) -> BTreeSet<LocalDoc> {
    let start = (block as u32) * crate::postings::BLOCK_SIZE;
    let end = (start + crate::postings::BLOCK_SIZE).min(segment.docs.len() as u32);
    (start..end).collect()
}

#[allow(clippy::too_many_arguments)]
fn evaluate_segment(
    snapshot: &Snapshot,
    segment: &Segment,
    expr: &Expr,
    options: &SearchOptions,
    analyzer: &Analyzer,
    allowed: Option<&BTreeSet<LocalDoc>>,
) -> BTreeMap<LocalDoc, MatchEvidence> {
    let in_scope = |ordinal: LocalDoc| allowed.map(|set| set.contains(&ordinal)).unwrap_or(true);
    match expr {
        Expr::All => segment
            .docs
            .iter()
            .enumerate()
            .filter(|(i, d)| in_scope(*i as u32) && snapshot.is_live(&d.key))
            .map(|(i, _)| (i as u32, MatchEvidence::default()))
            .collect(),
        Expr::Term {
            field,
            term,
            prefix,
            boost,
        } => term_matches(
            snapshot,
            segment,
            field.as_deref(),
            &analyzer.normalize_term(term),
            *prefix,
            *boost,
            options.prefix_limit,
            allowed,
        ),
        Expr::Phrase {
            field,
            terms,
            slop,
            boost,
        } => phrase_matches(
            snapshot,
            segment,
            field.as_deref(),
            terms,
            *slop,
            *boost,
            analyzer,
            allowed,
        ),
        Expr::And(children) => {
            let mut it = children.iter();
            let Some(first) = it.next() else {
                return BTreeMap::new();
            };
            let mut result = evaluate_segment(snapshot, segment, first, options, analyzer, allowed);
            for child in it {
                let right = evaluate_segment(snapshot, segment, child, options, analyzer, allowed);
                result.retain(|doc, left| {
                    if let Some(other) = right.get(doc) {
                        merge_evidence(left, other);
                        true
                    } else {
                        false
                    }
                });
            }
            result
        }
        Expr::Or(children) => {
            let mut result = BTreeMap::new();
            for child in children {
                for (doc, evidence) in
                    evaluate_segment(snapshot, segment, child, options, analyzer, allowed)
                {
                    merge_evidence(result.entry(doc).or_default(), &evidence);
                }
            }
            result
        }
        Expr::Not(child) => {
            let excluded = evaluate_segment(snapshot, segment, child, options, analyzer, allowed);
            segment
                .docs
                .iter()
                .enumerate()
                .filter(|(i, d)| {
                    in_scope(*i as u32)
                        && snapshot.is_live(&d.key)
                        && !excluded.contains_key(&(*i as u32))
                })
                .map(|(i, _)| (i as u32, MatchEvidence::default()))
                .collect()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn term_matches(
    snapshot: &Snapshot,
    segment: &Segment,
    field: Option<&str>,
    term: &str,
    prefix: bool,
    boost: f64,
    prefix_limit: usize,
    allowed: Option<&BTreeSet<LocalDoc>>,
) -> BTreeMap<LocalDoc, MatchEvidence> {
    let mut selected: Vec<(String, String)> = if prefix {
        segment
            .terms_with_prefix(field, term, prefix_limit)
            .into_iter()
            .map(|k| (k.field, k.term))
            .collect()
    } else {
        segment
            .terms
            .iter()
            .filter(|(f, t)| t == term && field.map(|wanted| wanted == f).unwrap_or(true))
            .cloned()
            .collect()
    };
    selected.sort();
    selected.dedup();
    let mut result = BTreeMap::new();
    for (field, actual_term) in selected {
        let document_frequency = global_df(snapshot, Some(&field), &actual_term);
        for posting in segment.posting(&field, &actual_term) {
            if allowed
                .map(|set| !set.contains(&posting.doc))
                .unwrap_or(false)
            {
                continue;
            }
            let Some(doc) = segment.document(posting.doc) else {
                continue;
            };
            if !snapshot.is_live(&doc.key) {
                continue;
            }
            let evidence = result
                .entry(posting.doc)
                .or_insert_with(MatchEvidence::default);
            evidence.score_parts.push(ScorePart {
                field: field.clone(),
                term: actual_term.clone(),
                frequency: posting.frequency(),
                document_frequency,
                boost,
            });
            evidence
                .ranges
                .entry(field.clone())
                .or_default()
                .extend(posting.offsets.iter().copied());
            *evidence.terms.entry(actual_term.clone()).or_default() += posting.frequency();
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn phrase_matches(
    snapshot: &Snapshot,
    segment: &Segment,
    requested_field: Option<&str>,
    terms: &[String],
    slop: u32,
    boost: f64,
    analyzer: &Analyzer,
    allowed: Option<&BTreeSet<LocalDoc>>,
) -> BTreeMap<LocalDoc, MatchEvidence> {
    if terms.is_empty() {
        return BTreeMap::new();
    }
    let normalized: Vec<_> = terms.iter().map(|t| analyzer.normalize_term(t)).collect();
    let fields: BTreeSet<String> = segment
        .terms
        .iter()
        .filter(|(_, t)| t == &normalized[0])
        .filter(|(f, _)| requested_field.map(|wanted| wanted == f).unwrap_or(true))
        .map(|(f, _)| f.clone())
        .collect();
    let mut result = BTreeMap::new();
    for field in fields {
        let lists: Vec<HashMap<u32, &Posting>> = normalized
            .iter()
            .map(|term| {
                segment
                    .posting(&field, term)
                    .iter()
                    .filter(|posting| {
                        allowed
                            .map(|set| set.contains(&posting.doc))
                            .unwrap_or(true)
                    })
                    .map(|p| (p.doc, p))
                    .collect()
            })
            .collect();
        if lists.iter().any(HashMap::is_empty) {
            continue;
        }
        for (&doc_id, first) in &lists[0] {
            if allowed.map(|set| !set.contains(&doc_id)).unwrap_or(false) {
                continue;
            }
            let Some(doc) = segment.document(doc_id) else {
                continue;
            };
            if !snapshot.is_live(&doc.key) {
                continue;
            }
            let Some(postings) = lists
                .iter()
                .map(|list| list.get(&doc_id).copied())
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let phrase_ranges = positional_ranges(&postings, slop);
            if phrase_ranges.is_empty() {
                continue;
            }
            let evidence = result.entry(doc_id).or_insert_with(MatchEvidence::default);
            evidence
                .ranges
                .entry(field.clone())
                .or_default()
                .extend(phrase_ranges.iter().copied());
            for (term, posting) in normalized.iter().zip(postings) {
                let df = global_df(snapshot, Some(&field), term);
                evidence.score_parts.push(ScorePart {
                    field: field.clone(),
                    term: term.clone(),
                    frequency: posting.frequency(),
                    document_frequency: df,
                    boost,
                });
                *evidence.terms.entry(term.clone()).or_default() += posting.frequency();
            }
            let _ = first;
        }
    }
    result
}

fn positional_ranges(postings: &[&Posting], slop: u32) -> Vec<TextRange> {
    let mut result = Vec::new();
    for (first_index, start_position) in postings[0].positions.iter().enumerate() {
        let mut previous = *start_position;
        let mut end_offset = postings[0].offsets[first_index].end;
        let mut ok = true;
        for posting in &postings[1..] {
            let upper = previous.saturating_add(slop).saturating_add(1);
            match posting
                .positions
                .iter()
                .enumerate()
                .find(|(_, p)| **p > previous && **p <= upper)
            {
                Some((idx, position)) => {
                    previous = *position;
                    end_offset = posting.offsets[idx].end;
                }
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            result.push(TextRange {
                start: postings[0].offsets[first_index].start,
                end: end_offset,
            });
        }
    }
    result
}

fn global_df(snapshot: &Snapshot, field: Option<&str>, term: &str) -> usize {
    let mut keys = BTreeSet::new();
    for segment in snapshot.segments() {
        for (key, postings) in segment.postings_for_term(term) {
            if field.map(|f| f == key.field.as_str()).unwrap_or(true) {
                for posting in postings {
                    if let Some(doc) = segment.document(posting.doc) {
                        if snapshot.is_live(&doc.key) {
                            keys.insert(doc.key.clone());
                        }
                    }
                }
            }
        }
    }
    keys.len()
}

fn merge_evidence(target: &mut MatchEvidence, other: &MatchEvidence) {
    let mut seen: BTreeSet<(String, String)> = target
        .score_parts
        .iter()
        .map(|p| (p.field.clone(), p.term.clone()))
        .collect();
    for part in &other.score_parts {
        if seen.insert((part.field.clone(), part.term.clone())) {
            target.score_parts.push(part.clone());
        }
    }
    for (field, ranges) in &other.ranges {
        let target_ranges = target.ranges.entry(field.clone()).or_default();
        target_ranges.extend(ranges);
        target_ranges.sort_by_key(|r| (r.start, r.end));
        target_ranges.dedup();
    }
    for (term, count) in &other.terms {
        target
            .terms
            .entry(term.clone())
            .and_modify(|v| *v = (*v).max(*count))
            .or_insert(*count);
    }
}

fn render_highlights(
    doc: &StoredDocument,
    ranges: &BTreeMap<String, Vec<TextRange>>,
    context: usize,
) -> Vec<Highlight> {
    let mut out = Vec::new();
    for (field, hits) in ranges {
        let Some(source) = doc
            .fields
            .iter()
            .find(|f| &f.name == field)
            .map(|f| f.text.as_str())
        else {
            continue;
        };
        for hit in hits.iter().take(3) {
            let mut start = (hit.start as usize).saturating_sub(context);
            while start > 0 && !source.is_char_boundary(start) {
                start -= 1;
            }
            let mut end = (hit.end as usize + context).min(source.len());
            while end < source.len() && !source.is_char_boundary(end) {
                end += 1;
            }
            out.push(Highlight {
                field: field.clone(),
                range: *hit,
                text: source[start..end].to_owned(),
            });
        }
    }
    out
}

#[cfg(test)]
mod heap_tests {
    use super::*;
    use crate::model::SearchHit;

    fn hit(key: &str, score: f64) -> HeapEntry {
        HeapEntry {
            hit: SearchHit {
                key: key.into(),
                score,
                highlights: vec![],
                matched_terms: Default::default(),
            },
        }
    }

    #[test]
    fn heap_peeks_and_pops_the_worst_ranked_hit() {
        let mut heap = std::collections::BinaryHeap::new();
        for i in 4..40u32 {
            heap.push(hit(&format!("d{i:02}"), 0.18));
        }
        // Equal scores: the lexicographically largest stable key is the worst
        // ranked hit and must surface at the top of the max-heap.
        assert_eq!(heap.peek().unwrap().hit.key, "d39");
        let popped: Vec<String> = (0..10).map(|_| heap.pop().unwrap().hit.key).collect();
        assert_eq!(
            popped,
            vec![
                "d39", "d38", "d37", "d36", "d35", "d34", "d33", "d32", "d31", "d30"
            ]
        );
    }

    #[test]
    fn heap_keeps_only_capacity_best_hits() {
        let mut heap = std::collections::BinaryHeap::new();
        for i in 0..50u32 {
            push_hit(&mut heap, hit(&format!("d{i:02}"), i as f64), 10);
        }
        assert_eq!(heap.len(), 10);
        // Lowest retained score is 40 (the ten best are 40..=49).
        assert_eq!(heap.peek().unwrap().hit.score, 40.0);
    }

    #[test]
    fn can_displace_uses_score_and_stable_key() {
        let worst = hit("d20", 1.0);
        assert!(can_displace(1.5, Some("d99"), &worst));
        assert!(!can_displace(0.5, Some("d00"), &worst));
        // Tied score: only a smaller key can displace.
        assert!(can_displace(1.0, Some("d19"), &worst));
        assert!(!can_displace(1.0, Some("d20"), &worst));
        assert!(!can_displace(1.0, Some("d21"), &worst));
        assert!(!can_displace(1.0, None, &worst));
    }
}

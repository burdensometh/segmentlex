mod parser;
pub mod reference;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::analysis::Analyzer;
use crate::catalog::Snapshot;
use crate::model::{Highlight, SearchHit, StoredDocument, TextRange};
use crate::postings::{Posting, Segment};
use crate::scoring::{Bm25, CorpusStats};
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

pub fn execute(snapshot: &Snapshot, expr: &Expr, options: &SearchOptions) -> Vec<SearchHit> {
    let stats = CorpusStats::from_snapshot(snapshot);
    let analyzer = Analyzer::v2();
    let mut hits = Vec::new();
    for segment in snapshot.segments() {
        let matches = evaluate_segment(snapshot, segment, expr, options, &analyzer);
        for (ordinal, evidence) in matches {
            let Some(doc) = segment.document(ordinal) else {
                continue;
            };
            if !snapshot.is_live(&doc.key) {
                continue;
            }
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
            hits.push(SearchHit {
                key: doc.key.clone(),
                score,
                highlights: render_highlights(doc, &evidence.ranges, options.highlight_context),
                matched_terms: evidence.terms,
            });
        }
    }
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.key.cmp(&b.key)));
    hits.into_iter()
        .skip(options.offset)
        .take(options.limit)
        .collect()
}

fn evaluate_segment(
    snapshot: &Snapshot,
    segment: &Segment,
    expr: &Expr,
    options: &SearchOptions,
    analyzer: &Analyzer,
) -> BTreeMap<LocalDoc, MatchEvidence> {
    match expr {
        Expr::All => segment
            .docs
            .iter()
            .enumerate()
            .filter(|(_, d)| snapshot.is_live(&d.key))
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
        ),
        Expr::And(children) => {
            let mut it = children.iter();
            let Some(first) = it.next() else {
                return BTreeMap::new();
            };
            let mut result = evaluate_segment(snapshot, segment, first, options, analyzer);
            for child in it {
                let right = evaluate_segment(snapshot, segment, child, options, analyzer);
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
                for (doc, evidence) in evaluate_segment(snapshot, segment, child, options, analyzer)
                {
                    merge_evidence(result.entry(doc).or_default(), &evidence);
                }
            }
            result
        }
        Expr::Not(child) => {
            let excluded = evaluate_segment(snapshot, segment, child, options, analyzer);
            segment
                .docs
                .iter()
                .enumerate()
                .filter(|(i, d)| snapshot.is_live(&d.key) && !excluded.contains_key(&(*i as u32)))
                .map(|(i, _)| (i as u32, MatchEvidence::default()))
                .collect()
        }
    }
}

fn term_matches(
    snapshot: &Snapshot,
    segment: &Segment,
    field: Option<&str>,
    term: &str,
    prefix: bool,
    boost: f64,
    prefix_limit: usize,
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

fn phrase_matches(
    snapshot: &Snapshot,
    segment: &Segment,
    requested_field: Option<&str>,
    terms: &[String],
    slop: u32,
    boost: f64,
    analyzer: &Analyzer,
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
                    .map(|p| (p.doc, p))
                    .collect()
            })
            .collect();
        if lists.iter().any(HashMap::is_empty) {
            continue;
        }
        for (&doc_id, first) in &lists[0] {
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

/// Work counters for the positional phrase matcher. `positions_examined`
/// counts reads of position-table entries; it grows with the total length of
/// the position tables, never with the square of a single table.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PhraseScanStats {
    pub positions_examined: usize,
    pub starts_examined: usize,
}

fn positional_ranges(postings: &[&Posting], slop: u32) -> Vec<TextRange> {
    positional_ranges_with_stats(postings, slop).0
}

/// Streaming positional phrase matcher.
///
/// Each phrase term owns one cursor into its position table. Cursors only
/// move forward, so a repeated-word-dense field is scanned once per term
/// table instead of rescanning from index zero for every start. The
/// semantics stay exactly those of a naive sliding-window scan: for each
/// occurrence of the first term the matcher greedily takes the leftmost
/// later position of each next term within `previous + slop + 1`, and fails
/// that start without backtracking when no such position exists.
///
/// Positions are strictly increasing inside one match, so a single token
/// position is never reused. The caller supplies postings for exactly one
/// (segment, document, field) instance: no cursor can carry across a field
/// boundary or a tombstoned document because the scan never runs across
/// documents.
fn positional_ranges_with_stats(
    postings: &[&Posting],
    slop: u32,
) -> (Vec<TextRange>, PhraseScanStats) {
    let mut stats = PhraseScanStats::default();
    let Some(first) = postings.first() else {
        return (Vec::new(), stats);
    };
    if first.positions.is_empty() || postings.iter().any(|p| p.positions.is_empty()) {
        return (Vec::new(), stats);
    }
    let mut cursors = vec![0usize; postings.len()];
    let mut ranges = Vec::new();
    for (start_index, &start_position) in first.positions.iter().enumerate() {
        stats.starts_examined += 1;
        let Some(start_range) = first.offsets.get(start_index) else {
            continue;
        };
        let mut previous = start_position;
        let mut end_offset = start_range.end;
        let mut matched = true;
        for (term_index, posting) in postings.iter().enumerate().skip(1) {
            let cursor = &mut cursors[term_index];
            let positions = &posting.positions;
            while *cursor < positions.len() {
                stats.positions_examined += 1;
                if positions[*cursor] > previous {
                    break;
                }
                *cursor += 1;
            }
            let Some(&candidate) = positions.get(*cursor) else {
                matched = false;
                break;
            };
            let upper = previous.saturating_add(slop).saturating_add(1);
            if candidate > upper {
                matched = false;
                break;
            }
            let Some(range) = posting.offsets.get(*cursor) else {
                matched = false;
                break;
            };
            previous = candidate;
            end_offset = range.end;
        }
        if matched {
            ranges.push(TextRange {
                start: start_range.start,
                end: end_offset,
            });
        }
    }
    (ranges, stats)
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
mod phrase_tests {
    use super::*;
    use crate::analysis::Analyzer;
    use crate::model::{TextRange, Token};
    use crate::query::reference::phrase_ranges_in_tokens;

    fn token(term: &str, position: u32, start: u32, end: u32) -> Token {
        Token {
            term: term.into(),
            position,
            start,
            end,
        }
    }

    /// Builds single-document postings from a token stream, mirroring what
    /// `Segment::build` produces for one field of one document.
    fn postings_from(tokens: &[Token], terms: &[String]) -> Vec<Posting> {
        terms
            .iter()
            .map(|term| {
                let mut positions = Vec::new();
                let mut offsets = Vec::new();
                for t in tokens.iter().filter(|t| &t.term == term) {
                    positions.push(t.position);
                    offsets.push(TextRange {
                        start: t.start,
                        end: t.end,
                    });
                }
                Posting {
                    doc: 0,
                    positions,
                    offsets,
                }
            })
            .collect()
    }

    fn analyze(text: &str) -> Vec<Token> {
        Analyzer::v2().analyze(text)
    }

    fn check(text: &str, terms: &[&str], slop: u32) {
        let tokens = analyze(text);
        let normalized: Vec<String> = terms.iter().map(|t| t.to_string()).collect();
        let postings = postings_from(&tokens, &normalized);
        let refs: Vec<&Posting> = postings.iter().collect();
        let (streamed, stats) = positional_ranges_with_stats(&refs, slop);
        let naive = phrase_ranges_in_tokens(&tokens, &normalized, slop);
        assert_eq!(streamed, naive, "text={text:?} terms={terms:?} slop={slop}");
        assert_eq!(naive, positional_ranges(&refs, slop));
        let total_positions: usize = postings.iter().map(|p| p.positions.len()).sum();
        // Each cursor advances at most once per start, so work is bounded by
        // the summed table lengths plus one revisit per (start, later term).
        let bound = total_positions + stats.starts_examined * postings.len().saturating_sub(1);
        assert!(
            stats.positions_examined <= bound,
            "scan work {} > bound {} (tables {}, starts {}) for {text:?}",
            stats.positions_examined,
            bound,
            total_positions,
            stats.starts_examined
        );
    }

    #[test]
    fn exact_phrase_on_repeated_words_matches_naive() {
        check("a a a a b", &["a", "b"], 0);
        check("a a a a", &["a", "a"], 0);
        check("a b a b a b", &["a", "b"], 0);
        check("x x x x x x x y", &["x", "y"], 0);
        check("a a a a a a a a a a b b b", &["a", "b"], 0);
        check("a a a", &["a", "a", "a"], 0);
        check("a a b a a b", &["a", "a", "b"], 0);
    }

    #[test]
    fn slop_nearness_matches_naive() {
        for slop in 0..4 {
            check("a x a y a b b", &["a", "b"], slop);
            check("a a a b b c c", &["a", "b", "c"], slop);
            check("a b a b", &["a", "b"], slop);
            check("a x x x b", &["a", "b"], slop);
            check("a b c d e", &["a", "c"], slop);
        }
    }

    #[test]
    fn repeated_word_phrases_match_naive_with_slop() {
        for slop in 0..3 {
            check("a a a a a a", &["a", "a"], slop);
            check("a a a a a a", &["a", "a", "a"], slop);
            check("a a a a a a b a a", &["a", "a", "b"], slop);
        }
    }

    #[test]
    fn no_match_and_empty_table_cases() {
        check("a b c a", &["b", "a"], 0);
        check("nothing here", &["a", "b"], 0);
        check("a b", &["c"], 0);
    }

    #[test]
    fn identical_terms_never_reuse_a_position() {
        let tokens = analyze("a a a");
        let terms = vec!["a".to_string(), "a".to_string()];
        let postings = postings_from(&tokens, &terms);
        let refs: Vec<&Posting> = postings.iter().collect();
        let ranges = positional_ranges(&refs, 0);
        assert_eq!(
            ranges,
            vec![
                TextRange { start: 0, end: 3 },
                TextRange { start: 2, end: 5 },
            ]
        );
    }

    fn lcg(state: &mut u64) -> u64 {
        *state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *state >> 33
    }

    #[test]
    fn randomized_streamed_ranges_match_naive_oracle() {
        // Deterministic pseudo-random token streams over a tiny alphabet stress
        // repeated-word density, slop windows and no-match tails at once.
        let mut state = 0x5eed_u64;
        for _case in 0..2000 {
            let len = 1 + (lcg(&mut state) % 24) as usize;
            let alphabet = ["a", "b", "c"];
            let mut tokens = Vec::new();
            for i in 0..len {
                let pick = (lcg(&mut state) % alphabet.len() as u64) as usize;
                tokens.push(token(alphabet[pick], i as u32, (i as u32) * 2, i as u32 * 2 + 1));
            }
            let term_count = 1 + (lcg(&mut state) % 3) as usize;
            let terms: Vec<String> = (0..term_count)
                .map(|_| alphabet[(lcg(&mut state) % 3) as usize].to_string())
                .collect();
            let slop = (lcg(&mut state) % 4) as u32;
            let postings = postings_from(&tokens, &terms);
            let refs: Vec<&Posting> = postings.iter().collect();
            let (streamed, _stats) = positional_ranges_with_stats(&refs, slop);
            let naive = phrase_ranges_in_tokens(&tokens, &terms, slop);
            assert_eq!(streamed, naive, "tokens={tokens:?} terms={terms:?} slop={slop}");
        }
    }

    #[test]
    fn monotone_cursors_do_not_rescan_long_dense_tables() {
        // 4000 "a" tokens followed by one "b". A naive rescan from index zero
        // for each "a" start would be quadratic; the streaming matcher must
        // stay near-linear in the summed table lengths.
        let mut tokens = Vec::new();
        for i in 0..4000u32 {
            tokens.push(token("a", i, i * 2, i * 2 + 1));
        }
        tokens.push(token("b", 10_000, 20_000, 20_001));
        let terms = vec!["a".to_string(), "b".to_string()];
        let postings = postings_from(&tokens, &terms);
        let refs: Vec<&Posting> = postings.iter().collect();
        let (ranges, stats) = positional_ranges_with_stats(&refs, 0);
        assert!(ranges.is_empty());
        let total_positions: usize = postings.iter().map(|p| p.positions.len()).sum();
        assert!(
            stats.positions_examined < 2 * total_positions + 8,
            "expected near-linear work, examined {} for {} positions",
            stats.positions_examined,
            total_positions
        );
        assert_eq!(ranges, phrase_ranges_in_tokens(&tokens, &terms, 0));
    }
}

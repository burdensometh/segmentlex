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
    execute_all(snapshot, expr, options)
        .into_iter()
        .skip(options.offset)
        .take(options.limit)
        .collect()
}

/// Executes the query and returns the complete result stream in the contract
/// order (BM25 score descending, stable key ascending) without offset/limit
/// truncation. Resumable cursors use this so a page boundary can be expressed
/// against the exact total order and tie groups are sliced atomically.
pub fn execute_all(snapshot: &Snapshot, expr: &Expr, options: &SearchOptions) -> Vec<SearchHit> {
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
    hits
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

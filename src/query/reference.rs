//! Slow document-at-a-time evaluator used as an independent correctness oracle.

use std::collections::BTreeSet;

use super::Expr;
use crate::analysis::Analyzer;
use crate::catalog::Snapshot;
use crate::model::{StoredDocument, TextRange, Token};

pub fn matching_keys(snapshot: &Snapshot, expr: &Expr) -> BTreeSet<String> {
    let analyzer = Analyzer::v2();
    snapshot
        .live_documents()
        .filter(|(_, _, doc)| matches_document(doc, expr, &analyzer))
        .map(|(_, _, doc)| doc.key.clone())
        .collect()
}

/// Naive sliding-window oracle for phrase hit ranges.
///
/// It rescans the token stream from the beginning for each occurrence of the
/// first phrase term, which is exactly the behaviour the streaming production
/// matcher must reproduce. Returns source UTF-8 ranges, one per match.
pub fn phrase_ranges_in_tokens(tokens: &[Token], terms: &[String], slop: u32) -> Vec<TextRange> {
    let mut ranges = Vec::new();
    if terms.is_empty() {
        return ranges;
    }
    for (idx, token) in tokens.iter().enumerate() {
        if token.term != terms[0].as_str() {
            continue;
        }
        let mut previous = token.position;
        let mut end = token.end;
        let mut search = idx + 1;
        let mut ok = true;
        for term in &terms[1..] {
            let upper = previous.saturating_add(slop).saturating_add(1);
            match tokens[search..].iter().position(|candidate| {
                candidate.position > previous
                    && candidate.position <= upper
                    && candidate.term == term.as_str()
            }) {
                Some(relative) => {
                    search += relative + 1;
                    previous = tokens[search - 1].position;
                    end = tokens[search - 1].end;
                }
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            ranges.push(TextRange {
                start: token.start,
                end,
            });
        }
    }
    ranges
}

pub fn matches_document(doc: &StoredDocument, expr: &Expr, analyzer: &Analyzer) -> bool {
    match expr {
        Expr::All => true,
        Expr::Term {
            field,
            term,
            prefix,
            ..
        } => doc
            .fields
            .iter()
            .filter(|f| {
                field
                    .as_ref()
                    .map(|wanted| wanted == &f.name)
                    .unwrap_or(true)
            })
            .any(|f| {
                analyzer.analyze(&f.text).iter().any(|t| {
                    if *prefix {
                        t.term.starts_with(term)
                    } else {
                        t.term == term.as_str()
                    }
                })
            }),
        Expr::Phrase {
            field, terms, slop, ..
        } => doc
            .fields
            .iter()
            .filter(|f| {
                field
                    .as_ref()
                    .map(|wanted| wanted == &f.name)
                    .unwrap_or(true)
            })
            .any(|f| phrase_in_tokens(&analyzer.analyze(&f.text), terms, *slop)),
        Expr::And(children) => children
            .iter()
            .all(|child| matches_document(doc, child, analyzer)),
        Expr::Or(children) => children
            .iter()
            .any(|child| matches_document(doc, child, analyzer)),
        Expr::Not(child) => !matches_document(doc, child, analyzer),
    }
}

fn phrase_in_tokens(tokens: &[Token], terms: &[String], slop: u32) -> bool {
    if terms.is_empty() {
        return false;
    }
    for (idx, token) in tokens.iter().enumerate() {
        if token.term != terms[0].as_str() {
            continue;
        }
        let mut previous = token.position;
        let mut search = idx + 1;
        let mut ok = true;
        for term in &terms[1..] {
            let upper = previous.saturating_add(slop).saturating_add(1);
            match tokens[search..].iter().position(|candidate| {
                candidate.position > previous
                    && candidate.position <= upper
                    && candidate.term == term.as_str()
            }) {
                Some(relative) => {
                    search += relative + 1;
                    previous = tokens[search - 1].position
                }
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            return true;
        }
    }
    false
}

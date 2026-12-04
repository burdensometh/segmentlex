//! Slow document-at-a-time evaluator used as an independent correctness oracle.

use std::collections::BTreeSet;

use super::Expr;
use crate::analysis::synonym::SynonymRegistry;
use crate::analysis::{Analyzer, apply_synonyms};
use crate::catalog::Snapshot;
use crate::model::{StoredDocument, Token};

/// Reference matching over a snapshot whose segments may carry different
/// synonym graph versions. Every document is evaluated with the rewrite
/// belonging to the segment that stores it.
pub fn matching_keys(
    snapshot: &Snapshot,
    expr: &Expr,
    registry: &SynonymRegistry,
) -> BTreeSet<String> {
    let analyzer = Analyzer::v2();
    let mut keys = BTreeSet::new();
    for (segment, _, doc) in snapshot.live_documents() {
        let rewritten = apply_synonyms(expr, registry.graph(segment.synonym_version));
        if matches_document(doc, &rewritten, &analyzer) {
            keys.insert(doc.key.clone());
        }
    }
    keys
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

//! Text analysis shared by indexing, query parsing and the slow reference path.

pub mod synonym;

use crate::model::Token;
use crate::query::Expr;
use synonym::SynonymGraph;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Analyzer {
    version: u16,
}

impl Default for Analyzer {
    fn default() -> Self {
        Self::v2()
    }
}

impl Analyzer {
    pub fn v1() -> Self {
        Self { version: 1 }
    }
    pub fn v2() -> Self {
        Self { version: 2 }
    }
    pub fn version(&self) -> u16 {
        self.version
    }

    /// Tokenizes Unicode alphanumeric runs. Offsets always point into the
    /// original UTF-8 string; lowercasing never changes those source ranges.
    pub fn analyze(&self, text: &str) -> Vec<Token> {
        let mut out = Vec::new();
        let mut start: Option<usize> = None;
        let mut position = 0u32;
        for (idx, ch) in text.char_indices() {
            let accepted = ch.is_alphanumeric() || (self.version >= 2 && ch == '_');
            match (start, accepted) {
                (None, true) => start = Some(idx),
                (Some(s), false) => {
                    out.push(self.make_token(text, s, idx, position));
                    position += 1;
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(s) = start {
            out.push(self.make_token(text, s, text.len(), position));
        }
        out
    }

    pub fn normalize_term(&self, value: &str) -> String {
        value.chars().flat_map(char::to_lowercase).collect()
    }

    fn make_token(&self, source: &str, start: usize, end: usize, position: u32) -> Token {
        Token {
            term: self.normalize_term(&source[start..end]),
            position,
            start: start as u32,
            end: end as u32,
        }
    }
}

/// Rewrites a query against one segment's write-time synonym graph.
///
/// Every alternative keeps the original field scope, so phrase paths can
/// never cross fields. Exchanged sequences are matched through real
/// postings whose positions are strictly increasing, which also rules out
/// any backwards position. With an empty/absent graph the expression is
/// returned structurally unchanged.
pub fn apply_synonyms(expr: &Expr, graph: Option<&SynonymGraph>) -> Expr {
    let Some(graph) = graph else {
        return expr.clone();
    };
    match expr {
        Expr::Term {
            field,
            term,
            prefix,
            boost,
        } => {
            if *prefix {
                // Prefix expansion is a dictionary operation; synonyms do not apply.
                return expr.clone();
            }
            let alternatives: Vec<Expr> = graph
                .term_paths(term)
                .into_iter()
                .map(|path| path_expr(field.clone(), path, *boost))
                .collect();
            disjoin(alternatives, expr)
        }
        Expr::Phrase {
            field,
            terms,
            slop,
            boost,
        } => {
            let alternatives: Vec<Expr> = graph
                .phrase_paths(terms)
                .into_iter()
                .map(|path| Expr::Phrase {
                    field: field.clone(),
                    terms: path,
                    slop: *slop,
                    boost: *boost,
                })
                .collect();
            disjoin(alternatives, expr)
        }
        Expr::And(children) => Expr::And(
            children
                .iter()
                .map(|child| apply_synonyms(child, Some(graph)))
                .collect(),
        ),
        Expr::Or(children) => Expr::Or(
            children
                .iter()
                .map(|child| apply_synonyms(child, Some(graph)))
                .collect(),
        ),
        Expr::Not(child) => Expr::Not(Box::new(apply_synonyms(child, Some(graph)))),
        Expr::All => expr.clone(),
    }
}

fn path_expr(field: Option<String>, path: Vec<String>, boost: f64) -> Expr {
    if path.len() == 1 {
        Expr::Term {
            field,
            term: path.into_iter().next().unwrap(),
            prefix: false,
            boost,
        }
    } else {
        Expr::Phrase {
            field,
            terms: path,
            slop: 0,
            boost,
        }
    }
}

fn disjoin(alternatives: Vec<Expr>, original: &Expr) -> Expr {
    let mut alternatives = alternatives;
    if alternatives.len() == 1 {
        alternatives.pop().unwrap()
    } else if alternatives.is_empty() {
        original.clone()
    } else {
        Expr::Or(alternatives)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_utf8_offsets() {
        let source = "Rust 数据库 CAFÉ";
        let tokens = Analyzer::v2().analyze(source);
        assert_eq!(
            tokens.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(),
            vec!["rust", "数据库", "café"]
        );
        for token in tokens {
            assert!(!source[token.start as usize..token.end as usize].is_empty());
        }
    }

    #[test]
    fn versions_disagree_only_on_underscore() {
        assert_eq!(Analyzer::v1().analyze("a_b").len(), 2);
        assert_eq!(Analyzer::v2().analyze("a_b").len(), 1);
    }
}

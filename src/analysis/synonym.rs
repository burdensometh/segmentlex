//! Versioned synonym graphs.
//!
//! A [`SynonymGraph`] belongs to one analysis version. Rules are symmetric:
//! registering `dog <-> [domestic, canine]` makes the single word expand into
//! the multi-word phrase *and* makes the multi-word phrase contract back to
//! the single word. The graph itself only stores normalized term sequences;
//! it never invents token positions or source offsets — those always come
//! from the original postings at query time.

use std::collections::{BTreeMap, BTreeSet};

use super::Analyzer;

/// Maximum number of term paths a phrase rewrite is allowed to enumerate.
/// The literal path is always included first, so this only truncates
/// synonym alternatives.
pub const MAX_PHRASE_PATHS: usize = 256;

/// Error returned while building or registering synonym graphs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SynonymError(pub String);

impl std::fmt::Display for SynonymError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "synonym graph error: {}", self.0)
    }
}

impl std::error::Error for SynonymError {}

fn error(message: impl Into<String>) -> SynonymError {
    SynonymError(message.into())
}

/// One symmetric synonym rule between two non-empty normalized term
/// sequences. A single-token side expands into the multi-token side and the
/// multi-token side contracts into it.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct SynonymRule {
    pub left: Vec<String>,
    pub right: Vec<String>,
}

impl SynonymRule {
    pub fn new(left: Vec<String>, right: Vec<String>) -> Self {
        Self { left, right }
    }
}

/// An immutable synonym graph for one analysis version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SynonymGraph {
    version: u16,
    /// Every normalized term sequence participating in a rule, mapped to the
    /// set of sequences it can be exchanged for.
    edges: BTreeMap<Vec<String>, BTreeSet<Vec<String>>>,
}

impl SynonymGraph {
    pub fn builder(version: u16) -> SynonymGraphBuilder {
        SynonymGraphBuilder {
            version,
            rules: Vec::new(),
        }
    }

    pub fn version(&self) -> u16 {
        self.version
    }

    pub fn rules(&self) -> impl Iterator<Item = SynonymRule> + '_ {
        let mut emitted = BTreeSet::new();
        let mut rules = Vec::new();
        for (from, targets) in &self.edges {
            for to in targets {
                let pair = if from < to {
                    (from.clone(), to.clone())
                } else {
                    (to.clone(), from.clone())
                };
                if emitted.insert(pair.clone()) {
                    rules.push(SynonymRule::new(pair.0, pair.1));
                }
            }
        }
        rules.into_iter()
    }

    /// Exchanges for a single normalized term: itself plus every sequence
    /// reachable through a one-step rule.
    pub fn term_paths(&self, term: &str) -> Vec<Vec<String>> {
        let key = vec![term.to_owned()];
        let mut paths = BTreeSet::new();
        paths.insert(key.clone());
        if let Some(targets) = self.edges.get(&key) {
            for target in targets {
                paths.insert(target.clone());
            }
        }
        paths.into_iter().collect()
    }

    /// Enumerates every term sequence a phrase can become after one exchange
    /// step at each position, including the literal input. Results are
    /// deduplicated and capped at [`MAX_PHRASE_PATHS`]; the literal path is
    /// always returned first so exact matches are never silently dropped.
    pub fn phrase_paths(&self, terms: &[String]) -> Vec<Vec<String>> {
        let literal = terms.to_vec();
        let mut paths: BTreeSet<Vec<String>> = BTreeSet::new();
        paths.insert(literal.clone());
        self.enumerate(terms, &mut paths);
        let mut ordered: Vec<Vec<String>> = paths.into_iter().collect();
        ordered.sort_by(|a, b| {
            if a == &literal {
                std::cmp::Ordering::Less
            } else if b == &literal {
                std::cmp::Ordering::Greater
            } else {
                a.cmp(b)
            }
        });
        ordered.truncate(MAX_PHRASE_PATHS);
        ordered
    }

    fn enumerate(&self, terms: &[String], out: &mut BTreeSet<Vec<String>>) {
        if out.len() >= MAX_PHRASE_PATHS {
            return;
        }
        for start in 0..terms.len() {
            for len in 1..=terms.len() - start {
                let window = &terms[start..start + len];
                let Some(targets) = self.edges.get(window) else {
                    continue;
                };
                for replacement in targets {
                    let mut candidate = Vec::with_capacity(terms.len() + replacement.len());
                    candidate.extend_from_slice(&terms[..start]);
                    candidate.extend_from_slice(replacement);
                    candidate.extend_from_slice(&terms[start + len..]);
                    if out.insert(candidate.clone()) && out.len() < MAX_PHRASE_PATHS {
                        self.enumerate(&candidate, out);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct SynonymGraphBuilder {
    version: u16,
    rules: Vec<SynonymRule>,
}

impl SynonymGraphBuilder {
    /// Registers a symmetric rule. Sides must be non-empty normalized token
    /// sequences; identical sides are rejected because they would form a
    /// self-loop.
    pub fn add_rule(
        mut self,
        analyzer: &Analyzer,
        left: &[&str],
        right: &[&str],
    ) -> Result<Self, SynonymError> {
        let left = normalize_side(analyzer, left)?;
        let right = normalize_side(analyzer, right)?;
        if left == right {
            return Err(error("a synonym rule cannot map a sequence to itself"));
        }
        self.rules.push(SynonymRule::new(left, right));
        Ok(self)
    }

    pub fn build(self) -> Result<SynonymGraph, SynonymError> {
        if self.version == 0 {
            return Err(error("synonym graph version 0 is reserved for no synonyms"));
        }
        let mut edges: BTreeMap<Vec<String>, BTreeSet<Vec<String>>> = BTreeMap::new();
        for rule in self.rules {
            let SynonymRule { left, right } = rule;
            let both_directions = [(left.clone(), right.clone()), (right, left)];
            for (from, to) in both_directions {
                if !edges.entry(from).or_default().insert(to) {
                    return Err(error("duplicate synonym rule"));
                }
            }
        }
        Ok(SynonymGraph {
            version: self.version,
            edges,
        })
    }
}

fn normalize_side(analyzer: &Analyzer, side: &[&str]) -> Result<Vec<String>, SynonymError> {
    if side.is_empty() {
        return Err(error("synonym rule side cannot be empty"));
    }
    let mut terms = Vec::with_capacity(side.len());
    for piece in side {
        let tokens = analyzer.analyze(piece);
        if tokens.is_empty() {
            return Err(error(format!("{piece:?} does not produce any tokens")));
        }
        for token in tokens {
            terms.push(token.term);
        }
    }
    Ok(terms)
}

/// Holds every synonym graph known to an index or query session. Version 0
/// is implicit and means "no synonym rules"; segments written before
/// synonym support carry that version and are always evaluated literally.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SynonymRegistry {
    graphs: BTreeMap<u16, SynonymGraph>,
}

impl SynonymRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, graph: SynonymGraph) -> Result<(), SynonymError> {
        let version = graph.version();
        if self.graphs.insert(version, graph).is_some() {
            return Err(error(format!(
                "synonym graph version {version} is already registered"
            )));
        }
        Ok(())
    }

    pub fn contains(&self, version: u16) -> bool {
        version == 0 || self.graphs.contains_key(&version)
    }

    pub fn graph(&self, version: u16) -> Option<&SynonymGraph> {
        self.graphs.get(&version)
    }

    pub fn versions(&self) -> impl Iterator<Item = u16> + '_ {
        self.graphs.keys().copied()
    }

    pub fn is_empty(&self) -> bool {
        self.graphs.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::Analyzer;

    fn graph() -> SynonymGraph {
        let analyzer = Analyzer::v2();
        SynonymGraph::builder(1)
            .add_rule(&analyzer, &["dog"], &["domestic", "canine"])
            .unwrap()
            .add_rule(&analyzer, &["nyc"], &["new", "york"])
            .unwrap()
            .build()
            .unwrap()
    }

    #[test]
    fn term_expands_to_phrase_and_phrase_contracts_to_term() {
        let g = graph();
        assert_eq!(
            g.term_paths("dog"),
            vec![
                vec!["dog".to_string()],
                vec!["domestic".to_string(), "canine".to_string()]
            ]
        );
        assert_eq!(g.term_paths("canine"), vec![vec!["canine".to_string()]]);
        // The multi-word side contracts through the symmetric rule.
        let paths = g.phrase_paths(&["domestic".to_string(), "canine".to_string()]);
        assert!(paths.contains(&vec!["dog".to_string()]));
        assert!(paths.contains(&vec!["domestic".to_string(), "canine".to_string()]));
    }

    #[test]
    fn phrase_enumeration_expands_single_tokens_in_context() {
        let g = graph();
        let paths = g.phrase_paths(&["a".to_string(), "nyc".to_string(), "b".to_string()]);
        assert!(paths.contains(&vec![
            "a".to_string(),
            "new".to_string(),
            "york".to_string(),
            "b".to_string()
        ]));
        // Literal path is always first.
        assert_eq!(
            paths[0],
            vec!["a".to_string(), "nyc".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn builder_rejects_empty_and_self_rules() {
        let analyzer = Analyzer::v2();
        assert!(
            SynonymGraph::builder(1)
                .add_rule(&analyzer, &[], &["x"])
                .is_err()
        );
        assert!(
            SynonymGraph::builder(1)
                .add_rule(&analyzer, &["..."], &["x"])
                .is_err()
        );
        assert!(
            SynonymGraph::builder(1)
                .add_rule(&analyzer, &["x"], &["X"])
                .is_err()
        );
        assert!(
            SynonymGraph::builder(0)
                .add_rule(&analyzer, &["a"], &["b"])
                .unwrap()
                .build()
                .is_err()
        );
    }

    #[test]
    fn registry_rejects_duplicate_versions() {
        let mut registry = SynonymRegistry::new();
        registry.register(graph()).unwrap();
        assert!(registry.register(graph()).is_err());
        assert!(registry.contains(0));
        assert!(registry.contains(1));
        assert!(!registry.contains(2));
    }

    #[test]
    fn phrase_paths_are_capped_but_keep_literal() {
        let analyzer = Analyzer::v2();
        let mut builder = SynonymGraph::builder(2);
        for idx in 0..40u8 {
            let word = format!("w{idx}");
            builder = builder
                .add_rule(&analyzer, &[word.as_str()], &["x", "y"])
                .unwrap();
        }
        let g = builder.build().unwrap();
        let input: Vec<String> = (0..40u8).map(|idx| format!("w{idx}")).collect();
        let paths = g.phrase_paths(&input);
        assert_eq!(paths.len(), MAX_PHRASE_PATHS);
        assert_eq!(paths[0], input);
    }
}

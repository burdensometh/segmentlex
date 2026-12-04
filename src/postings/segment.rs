use std::collections::{BTreeMap, BTreeSet};

use crate::analysis::Analyzer;
use crate::model::{DocOrdinal, Document, FieldStats, StoredDocument, TextRange};

pub type SegmentId = u64;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct PostingKey {
    pub field: String,
    pub term: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Posting {
    pub doc: DocOrdinal,
    pub positions: Vec<u32>,
    pub offsets: Vec<TextRange>,
}

impl Posting {
    pub fn frequency(&self) -> u32 {
        self.positions.len() as u32
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Segment {
    pub id: SegmentId,
    pub format_version: u16,
    pub analyzer_version: u16,
    /// Synonym graph version active when the segment was written. Zero
    /// means the segment predates synonym support and is queried literally.
    pub synonym_version: u16,
    pub docs: Vec<StoredDocument>,
    pub postings: BTreeMap<PostingKey, Vec<Posting>>,
    pub terms: BTreeSet<(String, String)>,
}

impl Segment {
    pub fn build(
        id: SegmentId,
        documents: Vec<Document>,
        analyzer: &Analyzer,
    ) -> Result<Self, String> {
        Self::build_with_synonyms(id, documents, analyzer, 0)
    }

    pub fn build_with_synonyms(
        id: SegmentId,
        documents: Vec<Document>,
        analyzer: &Analyzer,
        synonym_version: u16,
    ) -> Result<Self, String> {
        if documents.is_empty() {
            return Err("cannot build an empty segment".into());
        }
        let mut keys = BTreeSet::new();
        let mut docs = Vec::with_capacity(documents.len());
        let mut postings: BTreeMap<PostingKey, Vec<Posting>> = BTreeMap::new();

        for (ordinal, document) in documents.into_iter().enumerate() {
            if document.key.trim().is_empty() {
                return Err("document key cannot be empty".into());
            }
            if !keys.insert(document.key.clone()) {
                return Err(format!("duplicate document key in batch: {}", document.key));
            }
            let mut field_names = BTreeSet::new();
            let mut stats = BTreeMap::new();
            for field in &document.fields {
                if field.name.trim().is_empty() {
                    return Err(format!("empty field name in {}", document.key));
                }
                if !field_names.insert(field.name.clone()) {
                    return Err(format!(
                        "duplicate field {} in {}",
                        field.name, document.key
                    ));
                }
                let tokens = analyzer.analyze(&field.text);
                stats.insert(
                    field.name.clone(),
                    FieldStats {
                        token_count: tokens.len() as u32,
                    },
                );
                let mut local: BTreeMap<String, (Vec<u32>, Vec<TextRange>)> = BTreeMap::new();
                for token in tokens {
                    let entry = local.entry(token.term).or_default();
                    entry.0.push(token.position);
                    entry.1.push(TextRange {
                        start: token.start,
                        end: token.end,
                    });
                }
                for (term, (positions, offsets)) in local {
                    let key = PostingKey {
                        field: field.name.clone(),
                        term,
                    };
                    postings.entry(key).or_default().push(Posting {
                        doc: ordinal as DocOrdinal,
                        positions,
                        offsets,
                    });
                }
            }
            docs.push(StoredDocument {
                key: document.key,
                fields: document.fields,
                field_stats: stats,
            });
        }
        let terms = postings
            .keys()
            .map(|k| (k.field.clone(), k.term.clone()))
            .collect();
        // Synonym-stamped segments use the v3 codec layout; literal
        // segments stay on the frozen v2 layout.
        let format_version = if synonym_version == 0 { 2 } else { 3 };
        Ok(Self {
            id,
            format_version,
            analyzer_version: analyzer.version(),
            synonym_version,
            docs,
            postings,
            terms,
        })
    }

    pub fn posting(&self, field: &str, term: &str) -> &[Posting] {
        self.postings
            .get(&PostingKey {
                field: field.to_owned(),
                term: term.to_owned(),
            })
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn postings_for_term<'a>(
        &'a self,
        term: &'a str,
    ) -> impl Iterator<Item = (&'a PostingKey, &'a Vec<Posting>)> {
        self.postings
            .iter()
            .filter(move |(key, _)| key.term == term)
    }

    pub fn terms_with_prefix(
        &self,
        field: Option<&str>,
        prefix: &str,
        limit: usize,
    ) -> Vec<PostingKey> {
        self.terms
            .iter()
            .filter(|(f, t)| {
                field.map(|wanted| wanted == f).unwrap_or(true) && t.starts_with(prefix)
            })
            .take(limit)
            .map(|(field, term)| PostingKey {
                field: field.clone(),
                term: term.clone(),
            })
            .collect()
    }

    pub fn document(&self, ordinal: DocOrdinal) -> Option<&StoredDocument> {
        self.docs.get(ordinal as usize)
    }
}

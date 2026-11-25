//! Sparse term dictionary views with explicit continuation tokens.

use std::collections::BTreeSet;
use std::fmt;

use super::Segment;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictionaryEntry {
    pub field: String,
    pub term: String,
    pub document_frequency: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictionaryPage {
    pub entries: Vec<DictionaryEntry>,
    pub continuation: Option<String>,
    pub examined: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DictionaryError {
    ZeroLimit,
    InvalidContinuation,
}
impl fmt::Display for DictionaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroLimit => write!(f, "dictionary page limit must be positive"),
            Self::InvalidContinuation => write!(f, "invalid dictionary continuation"),
        }
    }
}
impl std::error::Error for DictionaryError {}

pub struct Dictionary<'a> {
    segments: Vec<&'a Segment>,
}

impl<'a> Dictionary<'a> {
    pub fn new(segments: impl IntoIterator<Item = &'a Segment>) -> Self {
        Self {
            segments: segments.into_iter().collect(),
        }
    }

    pub fn prefix(
        &self,
        field: Option<&str>,
        prefix: &str,
        limit: usize,
        continuation: Option<&str>,
    ) -> Result<DictionaryPage, DictionaryError> {
        if limit == 0 {
            return Err(DictionaryError::ZeroLimit);
        }
        let after = continuation.map(decode_key).transpose()?;
        let mut keys = BTreeSet::new();
        let mut examined = 0;
        for segment in &self.segments {
            for (f, t) in &segment.terms {
                if field.map(|wanted| wanted == f).unwrap_or(true) && t.starts_with(prefix) {
                    examined += 1;
                    keys.insert((f.clone(), t.clone()));
                }
            }
        }
        let mut filtered = keys
            .into_iter()
            .filter(|key| after.as_ref().map(|a| key > a).unwrap_or(true));
        let mut selected = Vec::new();
        for _ in 0..=limit {
            if let Some(key) = filtered.next() {
                selected.push(key)
            } else {
                break;
            }
        }
        let has_more = selected.len() > limit;
        if has_more {
            selected.pop();
        }
        let entries = selected
            .iter()
            .map(|(field, term)| DictionaryEntry {
                field: field.clone(),
                term: term.clone(),
                document_frequency: self.document_frequency(field, term),
            })
            .collect::<Vec<_>>();
        let continuation = if has_more {
            selected.last().map(|(f, t)| encode_key(f, t))
        } else {
            None
        };
        Ok(DictionaryPage {
            entries,
            continuation,
            examined,
        })
    }

    pub fn range(
        &self,
        field: &str,
        lower: &str,
        upper: &str,
        limit: usize,
    ) -> Result<DictionaryPage, DictionaryError> {
        if limit == 0 {
            return Err(DictionaryError::ZeroLimit);
        }
        let mut terms = BTreeSet::new();
        let mut examined = 0;
        for segment in &self.segments {
            for (f, t) in &segment.terms {
                if f == field && t.as_str() >= lower && t.as_str() < upper {
                    examined += 1;
                    terms.insert(t.clone());
                }
            }
        }
        let has_more = terms.len() > limit;
        let selected = terms.into_iter().take(limit).collect::<Vec<_>>();
        let entries = selected
            .iter()
            .map(|term| DictionaryEntry {
                field: field.into(),
                term: term.clone(),
                document_frequency: self.document_frequency(field, term),
            })
            .collect();
        let continuation = if has_more {
            selected.last().map(|t| encode_key(field, t))
        } else {
            None
        };
        Ok(DictionaryPage {
            entries,
            continuation,
            examined,
        })
    }

    fn document_frequency(&self, field: &str, term: &str) -> usize {
        let mut keys = BTreeSet::new();
        for segment in &self.segments {
            for posting in segment.posting(field, term) {
                if let Some(doc) = segment.document(posting.doc) {
                    keys.insert(doc.key.clone());
                }
            }
        }
        keys.len()
    }
}

fn encode_key(field: &str, term: &str) -> String {
    format!("{}:{}{}", field.len(), field, term)
}
fn decode_key(value: &str) -> Result<(String, String), DictionaryError> {
    let (length, rest) = value
        .split_once(':')
        .ok_or(DictionaryError::InvalidContinuation)?;
    let length: usize = length
        .parse()
        .map_err(|_| DictionaryError::InvalidContinuation)?;
    if length > rest.len() || !rest.is_char_boundary(length) {
        return Err(DictionaryError::InvalidContinuation);
    }
    Ok((rest[..length].into(), rest[length..].into()))
}

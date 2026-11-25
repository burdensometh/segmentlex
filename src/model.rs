use std::collections::BTreeMap;

pub type Generation = u64;
pub type DocOrdinal = u32;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Field {
    pub name: String,
    pub text: String,
}

impl Field {
    pub fn new(name: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            text: text.into(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Document {
    pub key: String,
    pub fields: Vec<Field>,
}

impl Document {
    pub fn new(key: impl Into<String>, fields: Vec<Field>) -> Self {
        Self {
            key: key.into(),
            fields,
        }
    }

    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.text.as_str())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Highlight {
    pub field: String,
    pub range: TextRange,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub key: String,
    pub score: f64,
    pub highlights: Vec<Highlight>,
    pub matched_terms: BTreeMap<String, u32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Token {
    pub term: String,
    pub position: u32,
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FieldStats {
    pub token_count: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredDocument {
    pub key: String,
    pub fields: Vec<Field>,
    pub field_stats: BTreeMap<String, FieldStats>,
}

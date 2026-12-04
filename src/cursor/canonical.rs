//! Deterministic canonical encodings of the query and the sort contract.
//!
//! A cursor must resume *the same read* after a restart, so the token carries
//! a canonical byte representation of:
//!
//! * the parsed [`Expr`] (equivalent surface syntax — whitespace, parentheses,
//!   `AND` adjacency and case folding — collapse to one tree encoding);
//! * the [`SortContract`]: ordering kind, contract version and the BM25
//!   parameters that determine scores and therefore the rank order;
//! * the result-shaping search parameters (`prefix_limit` affects bounded
//!   prefix expansion; `highlight_context` shapes returned highlights).
//!
//! `limit`/`offset` are deliberately excluded: a cursor owns its batch size
//! and its position, so pagination parameters are not part of the contract.

use crate::query::{Expr, SearchOptions};
use crate::scoring::Bm25;

pub const QUERY_CANON_VERSION: u8 = 1;
pub const SORT_CANON_VERSION: u16 = 1;

/// The single stable ranking order exposed by SegmentLex:
/// BM25 score descending with the stable document key as the total tie-break.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SortKind {
    Bm25ScoreDescKeyAsc = 1,
}

/// The sort contract a cursor is bound to. Two cursors with different
/// contracts can never be continued through one another's tokens.
#[derive(Clone, Debug, PartialEq)]
pub struct SortContract {
    pub version: u16,
    pub kind: SortKind,
    pub bm25: Bm25,
}

impl SortContract {
    /// The baseline ranking contract using the default BM25 parameters.
    pub fn stable() -> Self {
        Self {
            version: SORT_CANON_VERSION,
            kind: SortKind::Bm25ScoreDescKeyAsc,
            bm25: Bm25::default(),
        }
    }

    pub fn from_options(options: &SearchOptions) -> Self {
        Self {
            version: SORT_CANON_VERSION,
            kind: SortKind::Bm25ScoreDescKeyAsc,
            bm25: options.bm25.clone(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = CanonWriter::new();
        w.tag(b'S');
        w.u16(self.version);
        w.u8(self.kind as u8);
        w.f64(self.bm25.k1);
        w.f64(self.bm25.b);
        w.into_bytes()
    }
}

/// Everything about a search request that determines the ordered stream of
/// hits. Compared byte-for-byte (via the encodings) on every cursor advance.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundContract {
    pub query_canonical: Vec<u8>,
    pub sort: SortContract,
    pub prefix_limit: u64,
    pub highlight_context: u64,
}

impl BoundContract {
    pub fn from_request(expr: &Expr, options: &SearchOptions) -> Self {
        Self {
            query_canonical: encode_expr(expr),
            sort: SortContract::from_options(options),
            prefix_limit: options.prefix_limit as u64,
            highlight_context: options.highlight_context as u64,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = CanonWriter::new();
        w.tag(b'C');
        w.bytes(&self.query_canonical);
        w.bytes(&self.sort.encode());
        w.u64(self.prefix_limit);
        w.u64(self.highlight_context);
        w.into_bytes()
    }
}

/// Minimal deterministic little-endian byte writer with length-prefixed
/// strings, so encodings are unambiguous and independent of hash maps.
pub struct CanonWriter {
    out: Vec<u8>,
}

impl CanonWriter {
    pub fn new() -> Self {
        Self { out: Vec::new() }
    }
    pub fn tag(&mut self, tag: u8) {
        self.out.push(tag);
    }
    pub fn u8(&mut self, value: u8) {
        self.out.push(value);
    }
    pub fn u16(&mut self, value: u16) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }
    pub fn u32(&mut self, value: u32) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }
    pub fn u64(&mut self, value: u64) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }
    pub fn f64(&mut self, value: f64) {
        self.u64(value.to_bits());
    }
    pub fn bytes(&mut self, value: &[u8]) {
        self.u32(value.len() as u32);
        self.out.extend_from_slice(value);
    }
    pub fn string(&mut self, value: &str) {
        self.bytes(value.as_bytes());
    }
    pub fn opt_string(&mut self, value: Option<&str>) {
        match value {
            Some(text) => {
                self.u8(1);
                self.string(text);
            }
            None => self.u8(0),
        }
    }
    pub fn into_bytes(self) -> Vec<u8> {
        self.out
    }
}

impl Default for CanonWriter {
    fn default() -> Self {
        Self::new()
    }
}

/// Canonical encoding of a parsed query expression. Numeric `f64` boosts are
/// encoded by their IEEE-754 bits so equal values always encode equally.
pub fn encode_expr(expr: &Expr) -> Vec<u8> {
    let mut w = CanonWriter::new();
    w.tag(b'Q');
    w.u8(QUERY_CANON_VERSION);
    write_expr(&mut w, expr);
    w.into_bytes()
}

fn write_expr(w: &mut CanonWriter, expr: &Expr) {
    match expr {
        Expr::Term {
            field,
            term,
            prefix,
            boost,
        } => {
            w.u8(1);
            w.opt_string(field.as_deref());
            w.string(term);
            w.u8(*prefix as u8);
            w.f64(*boost);
        }
        Expr::Phrase {
            field,
            terms,
            slop,
            boost,
        } => {
            w.u8(2);
            w.opt_string(field.as_deref());
            w.u32(terms.len() as u32);
            for term in terms {
                w.string(term);
            }
            w.u32(*slop);
            w.f64(*boost);
        }
        Expr::And(children) => write_nary(w, 3, children),
        Expr::Or(children) => write_nary(w, 4, children),
        Expr::Not(child) => {
            w.u8(5);
            write_expr(w, child);
        }
        Expr::All => w.u8(6),
    }
}

fn write_nary(w: &mut CanonWriter, tag: u8, children: &[Expr]) {
    w.u8(tag);
    w.u32(children.len() as u32);
    for child in children {
        write_expr(w, child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::QueryParser;

    #[test]
    fn equivalent_surface_syntax_has_one_canonical_encoding() {
        let parser = QueryParser::default();
        let variants = [
            "rust AND title:merge",
            "rust title:merge",
            "(rust) AND (title:merge)",
            "RUST AND Title:merge", // term normalizes; field name is case-sensitive by design
        ];
        let encoded: Vec<Vec<u8>> = variants[..3]
            .iter()
            .map(|q| encode_expr(&parser.parse(q).unwrap()))
            .collect();
        assert_eq!(encoded[0], encoded[1]);
        assert_eq!(encoded[0], encoded[2]);
        // Field names are not normalized (index fields are exact names), so the
        // fourth query is a different contract — the cursor must reject it.
        let upper_field = encode_expr(&parser.parse(variants[3]).unwrap());
        assert_ne!(encoded[0], upper_field);
    }

    #[test]
    fn distinct_queries_and_bm25_contracts_differ() {
        let parser = QueryParser::default();
        let a = encode_expr(&parser.parse("quick").unwrap());
        let b = encode_expr(&parser.parse("quick fox").unwrap());
        assert_ne!(a, b);

        let mut opts = SearchOptions::default();
        let s1 = SortContract::from_options(&opts).encode();
        opts.bm25.k1 = 0.1;
        let s2 = SortContract::from_options(&opts).encode();
        assert_ne!(s1, s2);
    }
}

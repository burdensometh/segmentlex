//! Opaque signed cursor tokens.
//!
//! Token shape (all fields are covered by the MAC):
//!
//! ```text
//! slxcur1.<base64url(CursorPayload)>>.<base64url(HMAC-SHA256(secret, "slxcur1.<payload-b64>"))>
//! ```
//!
//! The payload binds the canonical query contract, the sort contract, the
//! fixed catalog generation and the last delivered result (its exact score
//! bits and stable document key). The random 128-bit cursor id ties the token
//! to the durable lease record used by garbage collection.

use super::canonical::BoundContract;
use super::crypto::{b64url_decode, b64url_encode, ct_eq, hmac_sha256};
use super::error::CursorError;
use crate::model::Generation;

pub const TOKEN_SCHEME: &str = "slxcur1";
pub const PAYLOAD_VERSION: u8 = 1;

/// The rank identity of the last delivered row. Because the result order is
/// `score descending (total_cmp), key ascending`, `(score_bits, key)` is a
/// strict boundary that cuts tie groups exactly once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Boundary {
    pub score_bits: u64,
    pub key: String,
}

/// All signed cursor state. This structure is encoded into the token and is
/// never trusted from an unauthenticated source without MAC verification.
#[derive(Clone, Debug, PartialEq)]
pub struct CursorPayload {
    pub version: u8,
    pub cursor_id: [u8; 16],
    pub generation: Generation,
    /// Unix milliseconds when the cursor was created.
    pub created_at_ms: u64,
    /// Unix milliseconds after which the cursor is rejected.
    pub expires_at_ms: u64,
    /// Fixed batch size for this read.
    pub page_size: u64,
    /// Number of rows delivered so far.
    pub delivered: u64,
    /// Number of pages delivered so far.
    pub page_index: u64,
    /// Bound query + sort + execution contract.
    pub contract: BoundContract,
    /// Last delivered result; `None` only for the initial start token.
    pub boundary: Option<Boundary>,
}

impl CursorPayload {
    /// Issues a fresh token signed with the index-local secret key.
    pub fn issue_token(&self, secret: &[u8; 32]) -> String {
        let body = encode_payload(self);
        let payload_b64 = b64url_encode(&body);
        let signed_message = format!("{TOKEN_SCHEME}.{payload_b64}");
        let mac = hmac_sha256(secret, signed_message.as_bytes());
        format!("{signed_message}.{}", b64url_encode(&mac))
    }

    /// Verifies the MAC and decodes the payload. Any tampering, wrong key or
    /// malformed encoding is reported as an authentication/token error.
    pub fn verify_token(raw: &str, secret: &[u8; 32]) -> Result<Self, CursorError> {
        let raw = raw.trim();
        let parts: Vec<&str> = raw.split('.').collect();
        if parts.len() != 3 || parts[0] != TOKEN_SCHEME {
            return Err(CursorError::InvalidToken(
                "expected slxcur1.<payload>.<mac> shape".into(),
            ));
        }
        let payload_bytes = b64url_decode(parts[1])
            .map_err(|_| CursorError::InvalidToken("payload is not valid base64url".into()))?;
        let mac_bytes = b64url_decode(parts[2])
            .map_err(|_| CursorError::InvalidToken("mac is not valid base64url".into()))?;
        if mac_bytes.len() != 32 {
            return Err(CursorError::InvalidToken("MAC must be 32 bytes".into()));
        }
        let signed_message = format!("{}.{}", parts[0], parts[1]);
        let expected_mac = hmac_sha256(secret, signed_message.as_bytes());
        if !ct_eq(&mac_bytes, &expected_mac) {
            return Err(CursorError::Authenticity(
                "HMAC mismatch: cursor was forged or tampered with".into(),
            ));
        }
        let payload = decode_payload(&payload_bytes)?;
        if payload.version != PAYLOAD_VERSION {
            return Err(CursorError::InvalidToken(format!(
                "unsupported payload version {}",
                payload.version
            )));
        }
        Ok(payload)
    }
}

// ---------------------------------------------------------------------------
// Binary payload codec (little-endian, length-prefixed, bounds-checked)
// ---------------------------------------------------------------------------

struct Writer {
    out: Vec<u8>,
}

impl Writer {
    fn new() -> Self {
        Self { out: Vec::new() }
    }
    fn u8(&mut self, v: u8) {
        self.out.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, v: &[u8]) {
        self.u32(v.len() as u32);
        self.out.extend_from_slice(v);
    }
    fn string(&mut self, v: &str) {
        self.bytes(v.as_bytes());
    }
    fn array16(&mut self, v: &[u8; 16]) {
        self.out.extend_from_slice(v);
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], CursorError> {
        if self.pos + n > self.data.len() {
            return Err(CursorError::InvalidToken("payload truncated".into()));
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }
    fn u8(&mut self) -> Result<u8, CursorError> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, CursorError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes(b.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, CursorError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
    }
    fn bytes(&mut self) -> Result<Vec<u8>, CursorError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
    fn string(&mut self) -> Result<String, CursorError> {
        let bytes = self.bytes()?;
        String::from_utf8(bytes)
            .map_err(|_| CursorError::InvalidToken("payload string is not UTF-8".into()))
    }
    fn array16(&mut self) -> Result<[u8; 16], CursorError> {
        let b = self.take(16)?;
        Ok(b.try_into().unwrap())
    }
    fn finish(self) -> Result<(), CursorError> {
        if self.pos != self.data.len() {
            return Err(CursorError::InvalidToken(
                "trailing bytes in payload".into(),
            ));
        }
        Ok(())
    }
}

fn encode_payload(p: &CursorPayload) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(p.version);
    w.array16(&p.cursor_id);
    w.u64(p.generation);
    w.u64(p.created_at_ms);
    w.u64(p.expires_at_ms);
    w.u64(p.page_size);
    w.u64(p.delivered);
    w.u64(p.page_index);
    w.bytes(&p.contract.encode());
    match &p.boundary {
        None => w.u8(0),
        Some(b) => {
            w.u8(1);
            w.u64(b.score_bits);
            w.string(&b.key);
        }
    }
    w.out
}

fn decode_payload(bytes: &[u8]) -> Result<CursorPayload, CursorError> {
    let mut r = Reader::new(bytes);
    let version = r.u8()?;
    let cursor_id = r.array16()?;
    let generation = r.u64()?;
    let created_at_ms = r.u64()?;
    let expires_at_ms = r.u64()?;
    let page_size = r.u64()?;
    let delivered = r.u64()?;
    let page_index = r.u64()?;
    let contract_bytes = r.bytes()?;
    let contract = decode_contract(&contract_bytes)?;
    let boundary = match r.u8()? {
        0 => None,
        1 => {
            let score_bits = r.u64()?;
            let key = r.string()?;
            Some(Boundary { score_bits, key })
        }
        other => {
            return Err(CursorError::InvalidToken(format!(
                "bad boundary tag {other}"
            )));
        }
    };
    r.finish()?;
    Ok(CursorPayload {
        version,
        cursor_id,
        generation,
        created_at_ms,
        expires_at_ms,
        page_size,
        delivered,
        page_index,
        contract,
        boundary,
    })
}

/// Decodes the nested [`BoundContract`] encoding produced by
/// [`super::canonical::BoundContract::encode`]. The contract encoding is itself
/// a length-prefixed writer stream, so parse it with the same reader.
fn decode_contract(bytes: &[u8]) -> Result<BoundContract, CursorError> {
    let mut r = Reader::new(bytes);
    let tag = r.u8()?;
    if tag != b'C' {
        return Err(CursorError::InvalidToken("bad contract tag".into()));
    }
    let query_canonical = r.bytes()?;
    let sort_bytes = r.bytes()?;
    let prefix_limit = r.u64()?;
    let highlight_context = r.u64()?;
    r.finish()?;

    let mut s = Reader::new(&sort_bytes);
    let sort_tag = s.u8()?;
    if sort_tag != b'S' {
        return Err(CursorError::InvalidToken("bad sort contract tag".into()));
    }
    let version = s.u16()?;
    let kind_tag = s.u8()?;
    if kind_tag != 1 {
        return Err(CursorError::InvalidToken(format!(
            "unknown sort kind {kind_tag}"
        )));
    }
    let k1_bits = s.u64()?;
    let b_bits = s.u64()?;
    s.finish()?;

    Ok(BoundContract {
        query_canonical,
        sort: super::canonical::SortContract {
            version,
            kind: super::canonical::SortKind::Bm25ScoreDescKeyAsc,
            bm25: crate::scoring::Bm25 {
                k1: f64::from_bits(k1_bits),
                b: f64::from_bits(b_bits),
            },
        },
        prefix_limit,
        highlight_context,
    })
}

// Reader helpers for u16 (the payload reader only had u32/u64).
impl<'a> Reader<'a> {
    fn u16(&mut self) -> Result<u16, CursorError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes(b.try_into().unwrap()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{Expr, SearchOptions};

    fn secret() -> [u8; 32] {
        let mut key = [0u8; 32];
        for (i, b) in key.iter_mut().enumerate() {
            *b = i as u8;
        }
        key
    }

    fn sample_payload() -> CursorPayload {
        let opts = SearchOptions::default();
        CursorPayload {
            version: PAYLOAD_VERSION,
            cursor_id: [7u8; 16],
            generation: 42,
            created_at_ms: 1_700_000_000_000,
            expires_at_ms: 1_700_000_001_000,
            page_size: 7,
            delivered: 14,
            page_index: 2,
            contract: BoundContract::from_request(&Expr::term("quick"), &opts),
            boundary: Some(Boundary {
                score_bits: 1.2345_f64.to_bits(),
                key: "tie-doc-007".into(),
            }),
        }
    }

    #[test]
    fn token_round_trips_with_all_bindings() {
        let key = secret();
        let payload = sample_payload();
        let token = payload.issue_token(&key);
        let decoded = CursorPayload::verify_token(&token, &key).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn token_with_wrong_secret_is_rejected() {
        let token = sample_payload().issue_token(&secret());
        let mut other = secret();
        other[0] ^= 0x01;
        assert!(matches!(
            CursorPayload::verify_token(&token, &other),
            Err(CursorError::Authenticity(_))
        ));
    }

    #[test]
    fn tampered_payload_is_rejected_even_if_reencoded() {
        let key = secret();
        let payload = sample_payload();
        let token = payload.issue_token(&key);
        let mut pieces = token.split('.');
        let scheme = pieces.next().unwrap();
        let payload_b64 = pieces.next().unwrap();
        let mac_b64 = pieces.next().unwrap();
        // Flip the final base64url character of the payload segment.
        let mut changed = payload_b64.to_string();
        let last = changed.pop().unwrap();
        changed.push(if last == 'A' { 'B' } else { 'A' });
        let tampered = format!("{scheme}.{changed}.{mac_b64}");
        assert!(matches!(
            CursorPayload::verify_token(&tampered, &key),
            Err(CursorError::Authenticity(_) | CursorError::InvalidToken(_))
        ));
    }

    #[test]
    fn forged_token_with_random_mac_is_rejected() {
        let key = secret();
        let body = encode_payload(&sample_payload());
        let forged = format!(
            "slxcur1.{}.{}",
            b64url_encode(&body),
            b64url_encode(&[0u8; 32])
        );
        assert!(matches!(
            CursorPayload::verify_token(&forged, &key),
            Err(CursorError::Authenticity(_))
        ));
    }
}

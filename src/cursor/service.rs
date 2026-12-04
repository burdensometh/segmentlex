//! Cursor lifecycle and page advancement against a [`Catalog`].
//!
//! The read is pinned to the generation recorded in the signed token. Every
//! advance reconstructs that generation's immutable manifest and segment
//! files from disk, replays the canonical query through the same deterministic
//! ranking used by [`crate::Snapshot::search`], and slices the total order at
//! the bound last result. Catalog mutations (writes, deletes, merges) publish
//! newer generations and never touch the pinned files while the cursor lease is
//! valid.

use std::time::Duration;

use super::canonical::BoundContract;
use super::crypto::hex as hex_bytes;
use super::crypto::sha256_hex;
use super::error::CursorError;
use super::store::{self, CursorRecord, RecordStatus};
use super::token::{Boundary, CursorPayload, PAYLOAD_VERSION};
use crate::catalog::Catalog;
use crate::model::{Generation, SearchHit};
use crate::query::{Expr, QueryParser, SearchOptions};

/// Default batch size when a caller does not specify one.
pub const DEFAULT_PAGE_SIZE: usize = 10;
/// Default absolute cursor validity: 30 minutes.
pub const DEFAULT_TTL: Duration = Duration::from_secs(30 * 60);

/// Configuration for a new cursor read.
#[derive(Clone, Debug)]
pub struct CursorConfig {
    /// Number of hits returned by each [`SearchCursor::next_page`].
    pub page_size: usize,
    /// Absolute validity window from creation (millisecond precision).
    pub ttl: Duration,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            page_size: DEFAULT_PAGE_SIZE,
            ttl: DEFAULT_TTL,
        }
    }
}

impl CursorConfig {
    pub fn new(page_size: usize, ttl: Duration) -> Result<Self, CursorError> {
        if page_size == 0 {
            return Err(CursorError::InvalidConfig(
                "cursor page_size must be at least 1".into(),
            ));
        }
        Ok(Self { page_size, ttl })
    }

    pub fn page_size(mut self, page_size: usize) -> Self {
        self.page_size = page_size;
        self
    }

    pub fn ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }
}

/// One delivered batch and the token that continues the read.
#[derive(Clone, Debug)]
pub struct CursorPage {
    /// The batch of hits in the contract's total rank order.
    pub hits: Vec<SearchHit>,
    /// Signed token bound to the last hit of this page; pass it to the next
    /// advance (or to a freshly opened process after restart).
    pub token: String,
    /// Zero-based index of this page within the cursor read.
    pub page_number: u64,
    /// Number of hits delivered across all pages so far.
    pub delivered: u64,
    /// Configured batch size.
    pub page_size: usize,
    /// Whether more hits remain after this page.
    pub has_more: bool,
    /// The fixed catalog generation this cursor reads.
    pub generation: Generation,
}

impl CursorPage {
    /// Alias for [`CursorPage::token`] for callers that prefer `next_cursor`.
    pub fn next_cursor(&self) -> &str {
        &self.token
    }

    /// The hits in this page.
    pub fn items(&self) -> &[SearchHit] {
        &self.hits
    }

    /// Consumes the page and returns its hits.
    pub fn into_hits(self) -> Vec<SearchHit> {
        self.hits
    }
}

/// A stateful handle to one resumable search read.
///
/// The handle keeps the request contract so repeated [`SearchCursor::next_page`]
/// calls need no query arguments. The durable, restart-safe continuation is
/// the token returned by [`SearchCursor::token`] (and embedded in every
/// [`CursorPage`]): dropping the handle — or the whole process — does not
/// close the cursor. Call [`SearchCursor::close`] (or
/// [`Catalog::close_cursor`]) to release the generation lease early.
#[derive(Debug)]
pub struct SearchCursor {
    catalog: Catalog,
    token: String,
    generation: Generation,
    expr: Expr,
    options: SearchOptions,
}

impl SearchCursor {
    /// The latest signed continuation token.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The pinned catalog generation.
    pub fn generation(&self) -> Generation {
        self.generation
    }

    /// Advances the read by one configured batch.
    ///
    /// On contract mismatch, expiry or an unrecoverable generation this returns
    /// an error and the cursor token/position are left unchanged.
    pub fn next_page(&mut self) -> Result<CursorPage, CursorError> {
        let page = self
            .catalog
            .advance_cursor(&self.token, &self.expr, &self.options)?;
        self.token = page.token.clone();
        Ok(page)
    }

    /// Convenience wrapper returning just the next batch of hits. An exhausted
    /// cursor returns an empty `Vec` (and keeps returning empty pages).
    pub fn next(&mut self) -> Result<Vec<SearchHit>, CursorError> {
        Ok(self.next_page()?.hits)
    }

    /// Alias for [`SearchCursor::next`] for callers that prefer `next_batch`.
    pub fn next_batch(&mut self) -> Result<Vec<SearchHit>, CursorError> {
        self.next()
    }

    /// Closes the cursor and releases its pinned generation lease.
    pub fn close(self) -> Result<(), CursorError> {
        self.catalog.close_cursor(&self.token)
    }

    /// Consumes the handle and returns its latest token for persistence.
    pub fn into_token(self) -> String {
        self.token
    }
}

/// Current wall-clock time in Unix milliseconds.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Accepts either a parsed [`Expr`] (by reference or value) or a raw query
/// string (parsed with the default [`QueryParser`]). This lets the high-level
/// cursor entry points be called in the same style as [`crate::Snapshot::search`]
/// (`&expr, &options`) or with persisted query text.
pub trait CursorQueryArg {
    fn into_cursor_expr(self) -> Result<Expr, CursorError>;
}

impl CursorQueryArg for &Expr {
    fn into_cursor_expr(self) -> Result<Expr, CursorError> {
        Ok(self.clone())
    }
}

impl CursorQueryArg for Expr {
    fn into_cursor_expr(self) -> Result<Expr, CursorError> {
        Ok(self)
    }
}

impl CursorQueryArg for &str {
    fn into_cursor_expr(self) -> Result<Expr, CursorError> {
        QueryParser::default()
            .parse(self)
            .map_err(|e| CursorError::InvalidToken(format!("query parse error: {e}")))
    }
}

impl CursorQueryArg for String {
    fn into_cursor_expr(self) -> Result<Expr, CursorError> {
        self.as_str().into_cursor_expr()
    }
}

impl Catalog {
    fn cursor_secret(&self) -> Result<[u8; 32], CursorError> {
        Ok(store::load_or_create_secret(&self.root())?)
    }

    /// Opens a new batched cursor for `expr`, binding the current catalog
    /// generation and the supplied query/sort contract.
    pub fn create_search_cursor(
        &self,
        expr: &Expr,
        options: &SearchOptions,
        config: CursorConfig,
    ) -> Result<SearchCursor, CursorError> {
        let generation = self.generation();
        self.create_search_cursor_at(generation, expr, options, config)
    }

    /// Opens a cursor pinned to an explicit published generation (used by
    /// [`crate::Snapshot::search_cursor`] for snapshots that predate the
    /// current catalog). The generation must be recoverable from its
    /// immutable manifest and segment files.
    pub fn create_search_cursor_at(
        &self,
        generation: Generation,
        expr: &Expr,
        options: &SearchOptions,
        config: CursorConfig,
    ) -> Result<SearchCursor, CursorError> {
        if config.page_size == 0 {
            return Err(CursorError::InvalidConfig(
                "cursor page_size must be at least 1".into(),
            ));
        }
        let secret = self.cursor_secret()?;
        let now = now_ms();
        let (cursor_id, id_hex) = store::new_cursor_id();
        let contract = BoundContract::from_request(expr, options);
        let expires_at_ms = now.saturating_add(config.ttl.as_millis() as u64);
        let payload = CursorPayload {
            version: PAYLOAD_VERSION,
            cursor_id,
            generation,
            created_at_ms: now,
            expires_at_ms,
            page_size: config.page_size as u64,
            delivered: 0,
            page_index: 0,
            contract,
            boundary: None,
        };
        let token = payload.issue_token(&secret);
        let record = CursorRecord {
            id: cursor_id,
            id_hex: id_hex.clone(),
            generation,
            created_at_ms: now,
            expires_at_ms,
            page_size: payload.page_size,
            delivered: 0,
            status: RecordStatus::Active,
            query_fingerprint: sha256_hex(&payload.contract.query_canonical),
            sort_fingerprint: sha256_hex(&payload.contract.sort.encode()),
        };
        store::write_record(&self.root(), &record)?;
        Ok(SearchCursor {
            catalog: self.clone(),
            token,
            generation,
            expr: expr.clone(),
            options: options.clone(),
        })
    }

    /// Parses a query string and opens a cursor with an explicit batch size and
    /// the default TTL — a compact entry point for CLI-style callers.
    pub fn open_cursor(
        &self,
        query: &str,
        options: &SearchOptions,
        page_size: usize,
    ) -> Result<SearchCursor, CursorError> {
        self.create_cursor_for_query(query, options, CursorConfig::new(page_size, DEFAULT_TTL)?)
    }

    /// Resumes a cursor from an opaque token, accepting either a parsed
    /// [`Expr`] or a query string. The supplied query/options must match the
    /// bound contract exactly; otherwise [`CursorError::ContractMismatch`] is
    /// returned and the original cursor is not advanced.
    pub fn resume_cursor<Q>(
        &self,
        token: &str,
        query: Q,
        options: &SearchOptions,
    ) -> Result<SearchCursor, CursorError>
    where
        Q: CursorQueryArg,
    {
        let expr = query.into_cursor_expr()?;
        self.resume_search_cursor(token, &expr, options)
    }

    /// Convenience constructor with an explicit batch size and the default TTL.
    /// The query may be a `&Expr`/`Expr` or a query string.
    pub fn search_cursor<Q>(
        &self,
        query: Q,
        options: &SearchOptions,
        page_size: usize,
    ) -> Result<SearchCursor, CursorError>
    where
        Q: CursorQueryArg,
    {
        let expr = query.into_cursor_expr()?;
        self.search_cursor_expr(&expr, options, page_size)
    }

    /// Concrete [`Expr`] + [`SearchOptions`] form of [`Catalog::search_cursor`].
    pub fn search_cursor_expr(
        &self,
        expr: &Expr,
        options: &SearchOptions,
        page_size: usize,
    ) -> Result<SearchCursor, CursorError> {
        self.create_search_cursor(expr, options, CursorConfig::new(page_size, DEFAULT_TTL)?)
    }

    /// Constructor that derives the batch size from [`SearchOptions::limit`]
    /// (falling back to the default page size when it is zero). Accepts either
    /// a parsed [`Expr`] or a query string.
    pub fn cursor<Q>(&self, query: Q, options: &SearchOptions) -> Result<SearchCursor, CursorError>
    where
        Q: CursorQueryArg,
    {
        let page_size = if options.limit == 0 {
            DEFAULT_PAGE_SIZE
        } else {
            options.limit
        };
        let expr = query.into_cursor_expr()?;
        self.search_cursor_expr(&expr, options, page_size)
    }

    /// Parses a query string and opens a cursor — convenient for CLI and
    /// tests that persist query text alongside the token.
    pub fn create_cursor_for_query(
        &self,
        query: &str,
        options: &SearchOptions,
        config: CursorConfig,
    ) -> Result<SearchCursor, CursorError> {
        let expr = QueryParser::default()
            .parse(query)
            .map_err(|e| CursorError::InvalidToken(format!("query parse error: {e}")))?;
        self.create_search_cursor(&expr, options, config)
    }

    /// Resumes a cursor from an opaque token produced by a previous process
    /// or handle. The supplied `expr`/`options` must match the bound contract
    /// exactly; otherwise [`CursorError::ContractMismatch`] is returned and
    /// the original cursor is not advanced.
    pub fn resume_search_cursor(
        &self,
        token: &str,
        expr: &Expr,
        options: &SearchOptions,
    ) -> Result<SearchCursor, CursorError> {
        let secret = self.cursor_secret()?;
        let payload = CursorPayload::verify_token(token, &secret)?;
        self.validate_resume(&payload, expr, options, now_ms())?;
        Ok(SearchCursor {
            catalog: self.clone(),
            token: token.trim().to_owned(),
            generation: payload.generation,
            expr: expr.clone(),
            options: options.clone(),
        })
    }

    /// Resumes a cursor from a token and a query string.
    pub fn resume_cursor_for_query(
        &self,
        token: &str,
        query: &str,
        options: &SearchOptions,
    ) -> Result<SearchCursor, CursorError> {
        let expr = QueryParser::default()
            .parse(query)
            .map_err(|e| CursorError::InvalidToken(format!("query parse error: {e}")))?;
        self.resume_search_cursor(token, &expr, options)
    }

    /// Stateless one-step advance: verifies the token and contract, delivers
    /// the next batch, and returns the page carrying the next token. This is
    /// the restart-friendly core used by [`SearchCursor::next_page`] and by
    /// external processes driving the protocol token-by-token. The query may
    /// be a parsed [`Expr`] or a query string.
    pub fn advance_cursor<Q>(
        &self,
        token: &str,
        query: Q,
        options: &SearchOptions,
    ) -> Result<CursorPage, CursorError>
    where
        Q: CursorQueryArg,
    {
        let expr = query.into_cursor_expr()?;
        let secret = self.cursor_secret()?;
        let raw = token.trim();
        let mut payload = CursorPayload::verify_token(raw, &secret)?;
        let now = now_ms();
        if now >= payload.expires_at_ms {
            let _ = store::delete_record(&self.root(), &hex_bytes(&payload.cursor_id));
            return Err(CursorError::Expired {
                expires_at_ms: payload.expires_at_ms,
                now_ms: now,
            });
        }
        let requested = BoundContract::from_request(&expr, options);
        check_contract(&payload.contract, &requested)?;

        let id_hex = hex_bytes(&payload.cursor_id);
        let record = store::read_record(&self.root(), &id_hex).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => CursorError::UnknownCursor(id_hex.clone()),
            _ => CursorError::Io(e),
        })?;
        if record.status != RecordStatus::Active {
            return Err(CursorError::Closed);
        }
        if record.generation != payload.generation {
            return Err(CursorError::InvalidToken(
                "durable record generation disagrees with signed token".into(),
            ));
        }

        // Reconstruct the exact pinned generation. Failure here means the
        // generation is unrecoverable: return before any state mutation.
        let snapshot = self.snapshot_at(payload.generation).map_err(|e| {
            CursorError::GenerationUnrecoverable {
                generation: payload.generation,
                detail: e.to_string(),
            }
        })?;

        // Cursor reads always see the full ranked stream under the bound
        // execution parameters; pagination is our keyset slice below.
        let exec_options = cursor_exec_options(&payload.contract);
        let ranked = crate::query::execute_all(&snapshot, &expr, &exec_options);

        let page_size = usize::try_from(payload.page_size)
            .unwrap_or(usize::MAX)
            .max(1);
        let start = match &payload.boundary {
            None => 0,
            Some(boundary) => boundary_index(&ranked, boundary, payload.generation)? + 1,
        };

        if start >= ranked.len() {
            // Already exhausted: hand back the same token and an empty page.
            return Ok(CursorPage {
                hits: Vec::new(),
                token: raw.to_owned(),
                page_number: payload.page_index,
                delivered: payload.delivered,
                page_size,
                has_more: false,
                generation: payload.generation,
            });
        }

        let end = start.saturating_add(page_size).min(ranked.len());
        let hits = ranked[start..end].to_vec();
        let has_more = end < ranked.len();
        let new_boundary = hits.last().map(|hit| Boundary {
            score_bits: hit.score.to_bits(),
            key: hit.key.clone(),
        });

        let next_delivered = payload.delivered.saturating_add(hits.len() as u64);
        let next_page_index = payload.page_index + 1;
        payload.delivered = next_delivered;
        payload.page_index = next_page_index;
        payload.boundary = new_boundary;
        // Expiry is absolute from creation; advancing never extends it.
        let next_token = payload.issue_token(&secret);

        // Persist progress on the lease record only after the page is computed.
        // The token is self-contained, so a crash here only replays one page.
        let updated = CursorRecord {
            delivered: next_delivered,
            ..record
        };
        store::write_record(&self.root(), &updated)?;

        Ok(CursorPage {
            hits,
            token: next_token,
            page_number: next_page_index - 1,
            delivered: next_delivered,
            page_size,
            has_more,
            generation: payload.generation,
        })
    }

    /// Verifies a token and closes (deletes) its durable lease. Idempotent for
    /// an already-missing record; an invalid/forged token is rejected.
    pub fn close_cursor(&self, token: &str) -> Result<(), CursorError> {
        let secret = self.cursor_secret()?;
        let payload = CursorPayload::verify_token(token.trim(), &secret)?;
        store::delete_record(&self.root(), &hex_bytes(&payload.cursor_id))?;
        Ok(())
    }

    /// Prunes expired cursor records and returns the number removed. This is
    /// also invoked lazily by [`Catalog::collect_garbage`].
    pub fn reap_expired_cursors(&self) -> Result<usize, CursorError> {
        Ok(store::prune_expired(&self.root(), now_ms())?)
    }

    /// Lists durable cursor records (including expired ones until pruned).
    pub fn list_cursor_records(&self) -> Result<Vec<CursorRecord>, CursorError> {
        Ok(store::list_records(&self.root())?)
    }

    fn validate_resume(
        &self,
        payload: &CursorPayload,
        expr: &Expr,
        options: &SearchOptions,
        now: u64,
    ) -> Result<(), CursorError> {
        if now >= payload.expires_at_ms {
            return Err(CursorError::Expired {
                expires_at_ms: payload.expires_at_ms,
                now_ms: now,
            });
        }
        let requested = BoundContract::from_request(expr, options);
        check_contract(&payload.contract, &requested)?;
        let id_hex = hex_bytes(&payload.cursor_id);
        let record = store::read_record(&self.root(), &id_hex).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => CursorError::UnknownCursor(id_hex),
            _ => CursorError::Io(e),
        })?;
        if record.status != RecordStatus::Active {
            return Err(CursorError::Closed);
        }
        if record.generation != payload.generation {
            return Err(CursorError::InvalidToken(
                "durable record generation disagrees with signed token".into(),
            ));
        }
        Ok(())
    }
}

/// Finds the exact bound row in the deterministic ranking and verifies its
/// score identity. Locating by the unique stable key and slicing after its
/// index is what makes tied-score groups impossible to duplicate or skip.
fn boundary_index(
    ranked: &[SearchHit],
    boundary: &Boundary,
    generation: Generation,
) -> Result<usize, CursorError> {
    let pos = ranked
        .iter()
        .position(|hit| hit.key == boundary.key)
        .ok_or_else(|| CursorError::GenerationUnrecoverable {
            generation,
            detail: format!(
                "bound document key {:?} is absent from pinned generation",
                boundary.key
            ),
        })?;
    let actual_bits = ranked[pos].score.to_bits();
    if actual_bits != boundary.score_bits {
        return Err(CursorError::GenerationUnrecoverable {
            generation,
            detail: format!(
                "bound document {:?} score changed under pinned generation",
                boundary.key
            ),
        });
    }
    Ok(pos)
}

fn check_contract(bound: &BoundContract, requested: &BoundContract) -> Result<(), CursorError> {
    if bound.query_canonical != requested.query_canonical {
        return Err(CursorError::ContractMismatch {
            component: "query",
            expected: sha256_hex(&bound.query_canonical),
            actual: sha256_hex(&requested.query_canonical),
        });
    }
    if bound.sort != requested.sort {
        return Err(CursorError::ContractMismatch {
            component: "sort",
            expected: format!("{:?}", bound.sort),
            actual: format!("{:?}", requested.sort),
        });
    }
    if bound.prefix_limit != requested.prefix_limit {
        return Err(CursorError::ContractMismatch {
            component: "prefix_limit",
            expected: bound.prefix_limit.to_string(),
            actual: requested.prefix_limit.to_string(),
        });
    }
    if bound.highlight_context != requested.highlight_context {
        return Err(CursorError::ContractMismatch {
            component: "highlight_context",
            expected: bound.highlight_context.to_string(),
            actual: requested.highlight_context.to_string(),
        });
    }
    Ok(())
}

/// Execution options for a cursor replay: pagination fields are replaced by
/// the full stream (the cursor slices itself), while every result-shaping
/// parameter comes from the bound contract.
fn cursor_exec_options(contract: &BoundContract) -> SearchOptions {
    SearchOptions {
        limit: usize::MAX,
        offset: 0,
        prefix_limit: contract.prefix_limit as usize,
        highlight_context: contract.highlight_context as usize,
        bm25: contract.sort.bm25.clone(),
    }
}

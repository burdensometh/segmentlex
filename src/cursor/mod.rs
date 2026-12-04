//! Resumable, unforgeable search cursors with stable batch delivery.
//!
//! A cursor binds four things inside a signed token:
//!
//! 1. the **canonical query** encoding (semantic Expr, independent of surface
//!    syntax);
//! 2. the **sort contract** (stable BM25-desc / key-asc ordering plus BM25
//!    parameters and result-shaping options);
//! 3. the **fixed catalog generation** (an immutable manifest + segment set,
//!    reconstructed from disk on every advance and across restarts);
//! 4. the **last delivered result** (exact score bits + stable document key),
//!    which is the keyset boundary for tie-safe pagination.
//!
//! Durable `cursors/<id>.cur` records act as leases: garbage collection keeps
//! every segment file referenced by a valid cursor's generation until the
//! cursor is closed or expires. The token is an HMAC-SHA256-signed,
//! base64url-encoded payload using an index-local secret, so clients cannot
//! forge a cursor bound to another query, generation or position.
//!
//! Typical in-process use:
//!
//! ```no_run
//! use segmentlex::{Catalog, QueryParser, SearchOptions};
//! use segmentlex::cursor::CursorConfig;
//!
//! # fn demo(catalog: &Catalog) -> Result<(), Box<dyn std::error::Error>> {
//! let expr = QueryParser::default().parse("rust OR merge")?;
//! let opts = SearchOptions::default();
//! let mut cursor = catalog
//!     .create_search_cursor(&expr, &opts, CursorConfig::default().page_size(5))?;
//! loop {
//!     let page = cursor.next_page()?;
//!     for hit in &page.hits {
//!         println!("{} {:.6}", hit.key, hit.score);
//!     }
//!     if !page.has_more {
//!         break;
//!     }
//! }
//! cursor.close()?;
//! # Ok(())
//! # }
//! ```
//!
//! Restart continuation uses the token string (`cursor.token()` or
//! `page.token`): reopen the [`Catalog`](crate::catalog::Catalog), call
//! [`resume_search_cursor`](crate::catalog::Catalog::resume_search_cursor) with
//! the same query/options, and continue paging. A mismatched contract or an
//! unrecoverable generation is rejected without advancing the original token.

mod canonical;
mod crypto;
mod error;
mod service;
pub(crate) mod store;
mod token;

pub use canonical::{BoundContract, SortContract, SortKind};
pub use error::CursorError;
pub use service::{
    CursorConfig, CursorPage, CursorQueryArg, DEFAULT_PAGE_SIZE, DEFAULT_TTL, SearchCursor,
};
pub use store::CursorRecord;
pub use token::{Boundary, CursorPayload, TOKEN_SCHEME};

pub(crate) use service::now_ms;

/// Convenient result alias for cursor operations.
pub type CursorResult<T> = Result<T, CursorError>;

/// Short alias for [`SearchCursor`], matching the common `Cursor` naming.
pub type Cursor = SearchCursor;

/// Short alias for [`CursorPage`].
pub type Page = CursorPage;

// Re-exported for tests and advanced callers that want the primitives.
pub use crypto::{b64url_decode, b64url_encode, hmac_sha256, sha256, sha256_hex};

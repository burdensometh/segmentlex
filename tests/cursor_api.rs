mod common;

use segmentlex::cursor::CursorConfig;
use segmentlex::{Catalog, QueryParser, SearchOptions};

fn populated_many(label: &str, n: usize) -> (common::TempIndex, Catalog) {
    let temp = common::TempIndex::new(label);
    let catalog = Catalog::create(&temp.path).unwrap();
    let writer = segmentlex::IndexWriter::new(catalog.clone());
    let mut batch = segmentlex::DocumentBatch::new();
    for i in 0..n {
        batch.push(common::doc(
            &format!("k{i:03}"),
            "stable title",
            &format!("identical body word number {i}"),
        ));
    }
    writer.commit(batch).unwrap();
    (temp, catalog)
}

#[test]
fn snapshot_cursor_is_pinned_to_snapshot_generation() {
    let (temp, catalog) = populated_many("snap-cursor", 12);
    let parser = QueryParser::default();
    let expr = parser.parse("body").unwrap();
    let opts = SearchOptions::default();

    // A snapshot at the current generation factory produces a working cursor.
    let snapshot = catalog.snapshot();
    let mut cursor = snapshot
        .cursor(
            &expr,
            &SearchOptions {
                limit: 4,
                ..opts.clone()
            },
        )
        .unwrap();
    assert_eq!(cursor.generation(), snapshot.generation());
    let page = cursor.next_page().unwrap();
    assert_eq!(page.hits.len(), 4);
    assert!(page.has_more);

    // Advance the catalog after the cursor/snapshot exist; the cursor keeps
    // reading the pinned generation (all 12 original docs).
    segmentlex::IndexWriter::new(catalog.clone())
        .delete(["k000", "k011"])
        .unwrap();
    let mut all = page.hits;
    loop {
        let page = cursor.next_page().unwrap();
        all.extend(page.hits);
        if !page.has_more {
            break;
        }
    }
    let got: Vec<String> = all.iter().map(|h| h.key.clone()).collect();
    let expected: Vec<String> = (0..12).map(|i| format!("k{i:03}")).collect();
    // "body" scores tie for every identical-shape document; key ascending is
    // the total tie-break, and the deleted keys remain visible in the pin.
    assert_eq!(got, expected);
    cursor.close().unwrap();
    let _ = temp;
    let _ = snapshot;
}

#[test]
fn string_based_open_and_resume_aliases_work() {
    let (temp, catalog) = populated_many("string-api", 6);
    let opts = SearchOptions::default();

    let mut cursor = catalog.open_cursor("body", &opts, 2).unwrap();
    let p1 = cursor.next_batch().unwrap();
    assert_eq!(
        p1.iter().map(|h| h.key.clone()).collect::<Vec<_>>(),
        vec!["k000", "k001"]
    );
    // Latest token now binds the k001 boundary (T1), not the start token.
    let token = cursor.token().to_owned();
    drop(cursor);

    // Resume through the string-query alias in a reopened catalog.
    drop(catalog);
    let catalog = Catalog::open(&temp.path).unwrap();
    let mut resumed = catalog.resume_cursor(&token, "body", &opts).unwrap();
    let p2 = resumed.next_page().unwrap();
    assert_eq!(
        p2.hits.iter().map(|h| h.key.clone()).collect::<Vec<_>>(),
        vec!["k002", "k003"]
    );
    assert_eq!(p2.items().len(), 2);
    let owned = p2.clone().into_hits();
    assert_eq!(owned.len(), 2);

    // Functional advance with a parsed expression continues the chain.
    let expr = QueryParser::default().parse("body").unwrap();
    let p3 = catalog.advance_cursor(&p2.token, &expr, &opts).unwrap();
    assert_eq!(
        p3.hits.iter().map(|h| h.key.clone()).collect::<Vec<_>>(),
        vec!["k004", "k005"]
    );
    assert!(!p3.has_more); // 6 total: 2 + 2 + 2
    catalog.close_cursor(&p3.token).unwrap();
}

#[test]
fn huge_page_size_does_not_overflow_or_panic() {
    let (_temp, catalog) = populated_many("huge-page", 5);
    let expr = QueryParser::default().parse("body").unwrap();
    let opts = SearchOptions::default();
    // usize::MAX batch size is clamped by the stream length.
    let config = CursorConfig::new(usize::MAX, std::time::Duration::from_secs(60)).unwrap();
    let mut cursor = catalog.create_search_cursor(&expr, &opts, config).unwrap();
    let page = cursor.next_page().unwrap();
    assert_eq!(page.hits.len(), 5);
    assert!(!page.has_more);
    cursor.close().unwrap();
}

#[test]
fn empty_result_cursor_delivers_empty_pages_and_stays_valid() {
    let (_temp, catalog) = populated_many("empty-result", 3);
    let expr = QueryParser::default()
        .parse("definitely-absent-term")
        .unwrap();
    let opts = SearchOptions::default();
    let mut cursor = catalog
        .create_search_cursor(&expr, &opts, CursorConfig::default().page_size(2))
        .unwrap();
    let p1 = cursor.next_page().unwrap();
    assert!(p1.hits.is_empty());
    assert!(!p1.has_more);
    // Repeated exhaustion calls keep returning empty pages with the same token.
    let p2 = cursor.next_page().unwrap();
    assert!(p2.hits.is_empty());
    assert_eq!(p2.token, p1.token);
    cursor.close().unwrap();
}

#[test]
fn multiple_concurrent_cursors_on_one_index_are_independent() {
    let (_temp, catalog) = populated_many("multi-cursor", 20);
    let expr = QueryParser::default().parse("body").unwrap();
    let opts = SearchOptions::default();
    let mut a = catalog
        .create_search_cursor(&expr, &opts, CursorConfig::default().page_size(5))
        .unwrap();
    let mut b = catalog
        .create_search_cursor(&expr, &opts, CursorConfig::default().page_size(7))
        .unwrap();

    let pa1 = a.next_page().unwrap();
    let pb1 = b.next_page().unwrap();
    assert_eq!(pa1.hits.len(), 5);
    assert_eq!(pb1.hits.len(), 7);
    // Both start at the same order head; their first keys agree.
    assert_eq!(pa1.hits[0].key, pb1.hits[0].key);

    let pa2 = a.next_page().unwrap();
    // A's second page continues after A's boundary (k005..k009), independent
    // of B's different batch size.
    assert_eq!(
        pa2.hits.iter().map(|h| h.key.clone()).collect::<Vec<_>>(),
        vec!["k005", "k006", "k007", "k008", "k009"]
    );
    let pb2 = b.next_page().unwrap();
    assert_eq!(pb2.hits.len(), 7); // k007..k013
    a.close().unwrap();
    b.close().unwrap();
}

#[test]
fn flexible_entry_points_accept_strings_and_exprs() {
    let (_temp, catalog) = populated_many("flexible", 4);
    let opts = SearchOptions::default();
    let expr = QueryParser::default().parse("body").unwrap();

    // `search_cursor` with a query string and explicit page size.
    let mut c1 = catalog.search_cursor("body", &opts, 2).unwrap();
    let p1 = c1.next_page().unwrap();
    assert_eq!(p1.hits.len(), 2);
    // Latest token binds the end of page 1; the record stays open for resume.
    let token = c1.token().to_owned();

    // `resume_cursor` with the same string query continues from that boundary.
    let mut c2 = catalog.resume_cursor(&token, "body", &opts).unwrap();
    let p2 = c2.next_page().unwrap();
    assert_eq!(
        p2.hits.iter().map(|h| h.key.clone()).collect::<Vec<_>>(),
        vec!["k002", "k003"]
    );
    c2.close().unwrap();
    drop(c1);

    // `search_cursor` with a parsed `&Expr` (codebase convention).
    let mut c3 = catalog.search_cursor(&expr, &opts, 1).unwrap();
    let p3 = c3.next_page().unwrap();
    assert_eq!(p3.hits.len(), 1);
    c3.close().unwrap();

    // Two-argument `cursor` derives page size from SearchOptions.limit and
    // accepts a string query as well.
    let opts_limited = SearchOptions {
        limit: 3,
        ..opts.clone()
    };
    let mut c4 = catalog.cursor("body", &opts_limited).unwrap();
    let p4 = c4.next_page().unwrap();
    assert_eq!(p4.hits.len(), 3);
    c4.close().unwrap();

    // Functional advance with a string query.
    let c5 = catalog.search_cursor(&expr, &opts, 10).unwrap();
    let t0 = c5.token().to_owned();
    drop(c5);
    let page = catalog.advance_cursor(&t0, "body", &opts).unwrap();
    assert_eq!(page.hits.len(), 4);
    assert!(!page.has_more);
    catalog.close_cursor(&page.token).unwrap();
}

#[test]
fn string_query_mismatch_is_rejected_through_generic_advance() {
    let (_temp, catalog) = populated_many("flex-mismatch", 4);
    let opts = SearchOptions::default();
    let cursor = catalog.search_cursor("body", &opts, 2).unwrap();
    let token = cursor.token().to_owned();
    drop(cursor);
    let err = catalog
        .advance_cursor(&token, "totally-different", &opts)
        .unwrap_err();
    assert!(matches!(
        err,
        segmentlex::CursorError::ContractMismatch { .. }
    ));
    // Original token still advances with the matching string query.
    let page = catalog.advance_cursor(&token, "body", &opts).unwrap();
    assert_eq!(page.hits.len(), 2);
    catalog.close_cursor(&page.token).unwrap();
}

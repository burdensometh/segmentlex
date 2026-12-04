mod common;

use std::path::PathBuf;
use std::time::Duration;

use segmentlex::cursor::CursorConfig;
use segmentlex::merge::Merger;
use segmentlex::{
    Catalog, CursorError, Document, DocumentBatch, Expr, Field, IndexWriter, QueryParser,
    SearchOptions,
};

fn tie_index(label: &str, n: usize) -> (common::TempIndex, Catalog) {
    let temp = common::TempIndex::new(label);
    let catalog = Catalog::create(&temp.path).unwrap();
    let writer = IndexWriter::new(catalog.clone());
    let mut batch = DocumentBatch::new();
    for i in 0..n {
        batch.push(Document::new(
            format!("tie-{i:02}"),
            vec![
                Field::new("title", "tie title word"),
                Field::new("body", "common tie phrase every document"),
            ],
        ));
    }
    writer.commit(batch).unwrap();
    (temp, catalog)
}

fn expected_tie_keys(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("tie-{i:02}")).collect()
}

fn all_keys(hits: &[segmentlex::SearchHit]) -> Vec<String> {
    hits.iter().map(|h| h.key.clone()).collect()
}

fn cursor_dir(temp: &common::TempIndex) -> PathBuf {
    temp.path.join("cursors")
}

fn record_files(temp: &common::TempIndex) -> Vec<PathBuf> {
    let dir = cursor_dir(temp);
    if !dir.exists() {
        return Vec::new();
    }
    std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "cur"))
        .collect()
}

fn segment_files(temp: &common::TempIndex) -> Vec<String> {
    let dir = temp.path.join("segments");
    std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|n| n.ends_with(".slx"))
        .collect()
}

fn record_field(temp: &common::TempIndex, field: &str) -> Option<String> {
    let path = record_files(temp).into_iter().next()?;
    let body = std::fs::read_to_string(path).unwrap();
    body.lines()
        .find(|l| l.starts_with(&format!("{field}\t")))
        .map(|l| l.split('\t').nth(1).unwrap().to_owned())
}

fn tie_request() -> (Expr, SearchOptions) {
    let expr = QueryParser::default().parse("tie").unwrap();
    (expr, SearchOptions::default())
}

#[test]
fn tie_score_pages_concatenate_to_exact_total_order() {
    let (_temp, catalog) = tie_index("tie-pages", 25);
    let (expr, opts) = tie_request();
    let mut cursor = catalog
        .create_search_cursor(&expr, &opts, CursorConfig::default().page_size(7))
        .unwrap();

    let mut collected = Vec::new();
    let mut page_count = 0;
    loop {
        let page = cursor.next_page().unwrap();
        assert!(page.hits.len() <= 7);
        // Every tie doc has identical BM25 score; the key tie-break must order
        // them deterministically inside every page.
        for hit in &page.hits {
            assert!(hit.score.is_finite());
        }
        collected.extend(all_keys(&page.hits));
        page_count += 1;
        if !page.has_more {
            break;
        }
    }
    assert_eq!(collected, expected_tie_keys(25));
    assert_eq!(page_count, 4); // 7 + 7 + 7 + 4

    // The concatenation must equal one unrestricted search on the same view.
    let full = catalog.snapshot().search(
        &expr,
        &SearchOptions {
            limit: 10_000,
            ..Default::default()
        },
    );
    assert_eq!(all_keys(&full), expected_tie_keys(25));
    assert_eq!(collected, all_keys(&full));
    cursor.close().unwrap();
}

#[test]
fn cursor_continues_after_reopen_every_page() {
    let (temp, catalog) = tie_index("restart-every-page", 25);
    drop(catalog);
    let (expr, opts) = tie_request();
    let config = CursorConfig::default().page_size(8);

    // Create the cursor in process A.
    let catalog = Catalog::open(&temp.path).unwrap();
    let cursor = catalog
        .create_search_cursor(&expr, &opts, config.clone())
        .unwrap();
    let mut token = cursor.token().to_owned();
    let generation = cursor.generation();
    drop(cursor);
    drop(catalog);

    // Each batch is fetched by a brand-new Catalog (same as a process restart),
    // using only the opaque token plus the same canonical request.
    let mut collected = Vec::new();
    let mut batches = 0;
    loop {
        let catalog = Catalog::open(&temp.path).unwrap();
        let page = catalog.advance_cursor(&token, &expr, &opts).unwrap();
        assert_eq!(page.generation, generation);
        collected.extend(all_keys(&page.hits));
        token = page.token;
        batches += 1;
        if !page.has_more {
            break;
        }
    }
    assert_eq!(collected, expected_tie_keys(25));
    assert_eq!(batches, 4); // 8 + 8 + 8 + 1
    assert!(record_files(&temp).len() == 1);

    // Closing through a reopened catalog releases the lease record.
    let catalog = Catalog::open(&temp.path).unwrap();
    catalog.close_cursor(&token).unwrap();
    assert!(record_files(&temp).is_empty());
}

#[test]
fn old_token_is_replayable_and_returns_identical_page() {
    let (_temp, catalog) = tie_index("replay", 10);
    let (expr, opts) = tie_request();
    let cursor = catalog
        .create_search_cursor(&expr, &opts, CursorConfig::default().page_size(3))
        .unwrap();
    let start_token = cursor.token().to_owned();

    let first = catalog.advance_cursor(&start_token, &expr, &opts).unwrap();
    assert_eq!(all_keys(&first.hits), vec!["tie-00", "tie-01", "tie-02"]);
    // Replaying the same start token must reproduce the same page and token.
    let replay = catalog.advance_cursor(&start_token, &expr, &opts).unwrap();
    assert_eq!(replay.hits, first.hits);
    assert_eq!(replay.token, first.token);

    // The advanced token continues exactly where the first page ended.
    let second = catalog.advance_cursor(&first.token, &expr, &opts).unwrap();
    assert_eq!(all_keys(&second.hits), vec!["tie-03", "tie-04", "tie-05"]);
}

#[test]
fn writes_deletes_and_merge_never_change_pinned_pages_and_gc_pins_files() {
    let (temp, catalog) = tie_index("mutations", 25);
    let (expr, opts) = tie_request();
    let config = CursorConfig::default().page_size(6);

    let cursor = catalog.create_search_cursor(&expr, &opts, config).unwrap();
    let mut token = cursor.token().to_owned();
    drop(cursor);

    // Page 1 is delivered before any mutation.
    let page1 = catalog.advance_cursor(&token, &expr, &opts).unwrap();
    assert_eq!(all_keys(&page1.hits), expected_tie_keys(25)[..6]);
    token = page1.token;

    // Advance the catalog with a deletion, a write and a full merge.
    IndexWriter::new(catalog.clone())
        .delete(["tie-00", "tie-24"])
        .unwrap();
    let mut extra = DocumentBatch::new();
    extra.push(Document::new(
        "newcomer",
        vec![Field::new("body", "tie common phrase arrives late")],
    ));
    IndexWriter::new(catalog.clone()).commit(extra).unwrap();
    let merger = Merger::new(catalog.clone());
    let receipt = merger.execute(merger.plan_all().unwrap()).unwrap();
    assert!(receipt.new_generation > 1);

    // GC must keep the pinned generation's segment (seg-000...001.slx) even
    // though it is no longer in the CURRENT manifest. The later seg-2 is not
    // part of the pinned generation and may be reclaimed.
    let pinned_segment = temp
        .path
        .join("segments")
        .join("seg-00000000000000000001.slx");
    assert!(pinned_segment.exists());
    let removed = catalog.collect_garbage().unwrap();
    assert!(pinned_segment.exists(), "pinned old segment was swept");
    assert!(
        removed
            .iter()
            .any(|p| p.file_name().unwrap() == "seg-00000000000000000002.slx"),
        "unpinned later orphan should be collectable: {removed:?}"
    );

    // Continue the SAME read against the frozen generation: the deleted docs
    // and the newcomer must not appear; ordering and tie boundaries stay exact.
    // `token` is page 1's token (boundary = tie-05), so the loop starts at
    // tie-06 and walks to the end.
    let mut rest = Vec::new();
    loop {
        let page = catalog.advance_cursor(&token, &expr, &opts).unwrap();
        rest.extend(all_keys(&page.hits));
        token = page.token.clone();
        if !page.has_more {
            break;
        }
    }
    let mut delivered = all_keys(&page1.hits);
    delivered.extend(rest);
    assert_eq!(delivered, expected_tie_keys(25));
    assert!(!delivered.contains(&"newcomer".to_string()));

    // Current view really did change (sanity on the test setup).
    let current = catalog.snapshot().search(
        &expr,
        &SearchOptions {
            limit: 10_000,
            ..Default::default()
        },
    );
    let current_keys = all_keys(&current);
    assert!(!current_keys.contains(&"tie-00".to_string()));
    assert!(!current_keys.contains(&"tie-24".to_string()));
    assert!(current_keys.contains(&"newcomer".to_string()));

    // Closing the cursor releases the pin; the old segment is then swept.
    catalog.close_cursor(&token).unwrap();
    let removed = catalog.collect_garbage().unwrap();
    assert!(
        removed
            .iter()
            .any(|p| p.file_name().unwrap() == "seg-00000000000000000001.slx"),
        "pinned segment should be reclaimed after close: {removed:?}"
    );
    assert!(!pinned_segment.exists());
}

#[test]
fn contract_mismatch_is_rejected_and_original_cursor_does_not_advance() {
    let (temp, catalog) = tie_index("mismatch", 12);
    let (expr, opts) = tie_request();
    let mut cursor = catalog
        .create_search_cursor(&expr, &opts, CursorConfig::default().page_size(4))
        .unwrap();
    let page1 = cursor.next_page().unwrap();
    assert_eq!(
        all_keys(&page1.hits),
        vec!["tie-00", "tie-01", "tie-02", "tie-03"]
    );
    let token = cursor.token().to_owned();
    assert_eq!(record_field(&temp, "delivered"), Some("4".into()));

    // Different query -> reject.
    let other_expr = QueryParser::default().parse("no-such-term-xyz").unwrap();
    let err = catalog
        .advance_cursor(&token, &other_expr, &opts)
        .unwrap_err();
    assert!(matches!(
        err,
        CursorError::ContractMismatch {
            component: "query",
            ..
        }
    ));

    // Different BM25 parameters -> different sort contract -> reject.
    let mut altered_sort = opts.clone();
    altered_sort.bm25.k1 = 0.0;
    let err = catalog
        .advance_cursor(&token, &expr, &altered_sort)
        .unwrap_err();
    assert!(matches!(
        err,
        CursorError::ContractMismatch {
            component: "sort",
            ..
        }
    ));

    // Different prefix expansion limit -> reject.
    let mut altered_prefix = opts.clone();
    altered_prefix.prefix_limit = 1;
    let err = catalog
        .advance_cursor(&token, &expr, &altered_prefix)
        .unwrap_err();
    assert!(matches!(
        err,
        CursorError::ContractMismatch {
            component: "prefix_limit",
            ..
        }
    ));

    // A resume with mismatched parameters fails eagerly too.
    let err = catalog
        .resume_search_cursor(&token, &other_expr, &opts)
        .unwrap_err();
    assert!(matches!(err, CursorError::ContractMismatch { .. }));

    // No failed call advanced the durable position.
    assert_eq!(record_field(&temp, "delivered"), Some("4".into()));

    // The original handle/token continue exactly at tie-04.
    let page2 = cursor.next_page().unwrap();
    assert_eq!(
        all_keys(&page2.hits),
        vec!["tie-04", "tie-05", "tie-06", "tie-07"]
    );
    assert_eq!(record_field(&temp, "delivered"), Some("8".into()));

    // A correct resume in a fresh handle works.
    let resumed = catalog
        .resume_search_cursor(cursor.token(), &expr, &opts)
        .unwrap();
    assert_eq!(resumed.generation(), cursor.generation());
}

#[test]
fn forged_and_tampered_tokens_are_rejected() {
    let (temp, catalog) = tie_index("forgery", 6);
    let (expr, opts) = tie_request();
    let cursor = catalog
        .create_search_cursor(&expr, &opts, CursorConfig::default().page_size(2))
        .unwrap();
    let token = cursor.token().to_owned();

    // Garbage shape.
    assert!(matches!(
        catalog.advance_cursor("not-a-cursor", &expr, &opts),
        Err(CursorError::InvalidToken(_))
    ));

    // Well-formed structure with a zeroed MAC -> authenticity failure.
    let pieces: Vec<&str> = token.split('.').collect();
    let forged = format!(
        "{}.{}.{}",
        pieces[0],
        pieces[1],
        segmentlex::cursor::b64url_encode(&[0u8; 32])
    );
    assert!(matches!(
        catalog.advance_cursor(&forged, &expr, &opts),
        Err(CursorError::Authenticity(_)) | Err(CursorError::InvalidToken(_))
    ));

    // Tampered payload character -> MAC failure.
    let mut changed = pieces[1].to_string();
    let last = changed.pop().unwrap();
    changed.push(if last == 'A' { 'B' } else { 'A' });
    let tampered = format!("{}.{changed}.{}", pieces[0], pieces[2]);
    assert!(matches!(
        catalog.advance_cursor(&tampered, &expr, &opts),
        Err(CursorError::Authenticity(_)) | Err(CursorError::InvalidToken(_))
    ));

    // The genuine token still advances.
    let page = catalog.advance_cursor(&token, &expr, &opts).unwrap();
    assert_eq!(all_keys(&page.hits), vec!["tie-00", "tie-01"]);
    let _ = temp;
}

#[test]
fn unrecoverable_generation_is_rejected_without_advancing() {
    // Scenario A: the pinned versioned manifest is gone after the catalog
    // advanced to a new generation.
    let (temp, catalog) = tie_index("lost-manifest", 8);
    let (expr, opts) = tie_request();
    let mut cursor = catalog
        .create_search_cursor(&expr, &opts, CursorConfig::default().page_size(3))
        .unwrap();
    let page1 = cursor.next_page().unwrap();
    assert_eq!(all_keys(&page1.hits), vec!["tie-00", "tie-01", "tie-02"]);
    let token = cursor.token().to_owned();
    assert_eq!(record_field(&temp, "delivered"), Some("3".into()));

    // Advance the catalog so the cursor generation is no longer current.
    IndexWriter::new(catalog.clone())
        .delete(["tie-07"])
        .unwrap();
    let manifest_path = temp
        .path
        .join("manifests")
        .join("manifest-00000000000000000001.txt");
    std::fs::remove_file(&manifest_path).unwrap();

    let err = catalog.advance_cursor(&token, &expr, &opts).unwrap_err();
    assert!(matches!(
        err,
        CursorError::GenerationUnrecoverable { generation: 1, .. }
    ));
    // Original cursor state untouched.
    assert_eq!(record_field(&temp, "delivered"), Some("3".into()));
    assert!(record_files(&temp).len() == 1);

    // Scenario B: a pinned segment file is missing.
    let (temp2, catalog2) = tie_index("lost-segment", 8);
    let mut cursor2 = catalog2
        .create_search_cursor(&expr, &opts, CursorConfig::default().page_size(3))
        .unwrap();
    let p1 = cursor2.next_page().unwrap();
    let token2 = cursor2.token().to_owned();
    assert_eq!(p1.hits.len(), 3);
    IndexWriter::new(catalog2.clone())
        .delete(["tie-07"])
        .unwrap();
    let seg = temp2
        .path
        .join("segments")
        .join("seg-00000000000000000001.slx");
    std::fs::remove_file(&seg).unwrap();
    let err = catalog2.advance_cursor(&token2, &expr, &opts).unwrap_err();
    assert!(matches!(
        err,
        CursorError::GenerationUnrecoverable { generation: 1, .. }
    ));
    assert_eq!(record_field(&temp2, "delivered"), Some("3".into()));
}

#[test]
fn expired_cursor_releases_lease_and_files_after_reaping() {
    let (temp, catalog) = common::populated("cursor-expiry");
    let expr = Expr::All;
    let opts = SearchOptions::default();
    let mut cursor = catalog
        .create_search_cursor(
            &expr,
            &opts,
            CursorConfig::new(2, Duration::from_millis(120)).unwrap(),
        )
        .unwrap();
    let page = cursor.next_page().unwrap();
    assert_eq!(page.hits.len(), 2);
    let token = cursor.token().to_owned();

    // Merge retires the two generation-2 segments while the cursor is valid.
    let merger = Merger::new(catalog.clone());
    merger.execute(merger.plan_all().unwrap()).unwrap();
    let protected = catalog.collect_garbage().unwrap();
    assert!(protected.is_empty(), "valid cursor must pin old segments");
    assert_eq!(segment_files(&temp).len(), 3);

    std::thread::sleep(Duration::from_millis(250));
    let err = cursor.next_page().unwrap_err();
    assert!(matches!(err, CursorError::Expired { .. }));
    // Expiry path removed the record as part of the rejected advance.
    assert!(record_files(&temp).is_empty());

    let removed = catalog.collect_garbage().unwrap();
    let names: Vec<String> = removed
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(names.contains(&"seg-00000000000000000001.slx".to_string()));
    assert!(names.contains(&"seg-00000000000000000002.slx".to_string()));
    let _ = token;
}

#[test]
fn close_releases_pin_and_token_is_then_unknown() {
    let (temp, catalog) = common::populated("cursor-close");
    let expr = Expr::All;
    let opts = SearchOptions::default();
    let cursor = catalog
        .create_search_cursor(&expr, &opts, CursorConfig::default().page_size(2))
        .unwrap();
    let token = cursor.token().to_owned();
    cursor.close().unwrap();
    assert!(record_files(&temp).is_empty());

    // Record gone: the token can no longer advance.
    let err = catalog.advance_cursor(&token, &expr, &opts).unwrap_err();
    assert!(matches!(
        err,
        CursorError::UnknownCursor(_) | CursorError::Closed
    ));

    let merger = Merger::new(catalog.clone());
    merger.execute(merger.plan_all().unwrap()).unwrap();
    let removed = catalog.collect_garbage().unwrap();
    assert!(!removed.is_empty());
}

#[test]
fn cli_subprocesses_walk_the_whole_cursor_stream() {
    let (temp, catalog) = tie_index("cli-restart", 15);
    drop(catalog);
    let bin = env!("CARGO_BIN_EXE_segmentlex");
    let index = temp.path.display().to_string();
    let query = "tie";

    let output = std::process::Command::new(bin)
        .args(["cursor", "create", &index, query, "--page-size", "3"])
        .output()
        .expect("run segmentlex cursor create");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let token = stdout
        .lines()
        .find_map(|l| l.strip_prefix("TOKEN\t").map(str::to_owned))
        .expect("create prints TOKEN");
    assert!(token.starts_with("slxcur1."));

    let mut keys = Vec::new();
    let mut token = token;
    for _ in 0..10 {
        let output = std::process::Command::new(bin)
            .args(["cursor", "next", &index, &token, query])
            .output()
            .expect("run segmentlex cursor next");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut has_more = false;
        for line in stdout.lines() {
            if let Some(rest) = line.strip_prefix("HIT\t") {
                let mut parts = rest.split('\t');
                keys.push(parts.next().unwrap().to_owned());
            } else if let Some(rest) = line.strip_prefix("PAGE\t") {
                let fields: Vec<&str> = rest.split('\t').collect();
                has_more = fields[2] == "1";
            } else if let Some(next) = line.strip_prefix("TOKEN\t") {
                token = next.to_owned();
            }
        }
        if !has_more {
            break;
        }
    }
    assert_eq!(keys, expected_tie_keys(15));

    // A mismatched query in a fresh process is rejected with non-zero status.
    let bad = std::process::Command::new(bin)
        .args([
            "cursor",
            "next",
            &index,
            &token,
            "completely-different-query",
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("contract mismatch"));
}

#[test]
fn cursor_error_and_config_surface_is_public() {
    let cfg = CursorConfig::new(0, Duration::from_secs(1));
    assert!(matches!(cfg, Err(CursorError::InvalidConfig(_))));
    let cfg = CursorConfig::new(3, Duration::from_secs(1))
        .unwrap()
        .page_size(9);
    assert_eq!(cfg.page_size, 9);
    assert!(segmentlex::cursor::SortContract::stable().bm25.k1 == 1.2);
}

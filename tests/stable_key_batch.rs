//! Stable-key replacement: atomic mixed add/replace batches, whole-batch
//! failure, fault boundaries, optimistic conflict winners, snapshot isolation
//! and reopen consistency across queries / term frequencies / highlights.

mod common;

use std::collections::BTreeSet;
use std::process::Command;

use segmentlex::verify;
use segmentlex::{
    Catalog, CatalogError, Document, DocumentBatch, Expr, FaultPoint, Field, IndexWriter,
    QueryParser, SearchOptions, Snapshot,
};

fn search_keys(snapshot: &Snapshot, query: &str) -> Vec<String> {
    let expr = QueryParser::default().parse(query).unwrap();
    let mut keys = snapshot
        .search(
            &expr,
            &SearchOptions {
                limit: usize::MAX,
                ..SearchOptions::default()
            },
        )
        .into_iter()
        .map(|hit| hit.key)
        .collect::<Vec<_>>();
    keys.sort();
    keys
}

fn live_key_set(snapshot: &Snapshot) -> BTreeSet<String> {
    snapshot.visible_keys()
}

fn field_text<'a>(doc: &'a segmentlex::model::StoredDocument, name: &str) -> &'a str {
    doc.fields
        .iter()
        .find(|f| f.name == name)
        .map(|f| f.text.as_str())
        .unwrap_or_else(|| panic!("missing field {name} in {}", doc.key))
}

#[test]
fn mixed_add_and_replace_publishes_one_complete_version_per_key() {
    let (temp, catalog) = common::populated("stable-mixed");
    let before_generation = catalog.generation();
    let before_next_id = catalog.snapshot().manifest().next_segment_id;
    assert_eq!(before_generation, 2);
    assert_eq!(before_next_id, 3);

    // An old snapshot pinned before the commit must keep reading old versions.
    let old_snapshot = catalog.snapshot();
    assert_eq!(search_keys(&old_snapshot, "builds"), vec!["a".to_owned()]);
    assert!(search_keys(&old_snapshot, "zzalphaxyz").is_empty());
    let old_a = old_snapshot
        .live_documents()
        .find(|(_, _, doc)| doc.key == "a")
        .unwrap()
        .2;
    assert_eq!(field_text(old_a, "body"), "quick brown fox builds an index");

    let mut batch = DocumentBatch::new();
    // Replacement of an existing stable key (complete new document).
    batch.push(common::doc(
        "a",
        "Replaced Rust title",
        "zzalphaxyz replaced body content",
    ));
    // Pure insertion in the same batch.
    batch.push(common::doc(
        "e",
        "Brand new key",
        "qqnewterm fresh document",
    ));

    let new_generation = IndexWriter::new(catalog.clone()).upsert(batch).unwrap();
    assert_eq!(new_generation, before_generation + 1);
    assert_eq!(catalog.generation(), before_generation + 1);

    let snapshot = catalog.snapshot();
    let manifest = snapshot.manifest();
    // The batch consumed exactly the next segment id and advanced it by one.
    assert_eq!(manifest.next_segment_id, before_next_id + 1);
    assert!(manifest.segments.iter().any(|m| m.id == before_next_id));
    // New manifest marks the OLD occurrence of `a` (segment 1) superseded and
    // never puts the replaced key into the delete tombstone set.
    assert!(!manifest.deleted.contains("a"));
    assert!(manifest.superseded.contains(&(1, "a".to_owned())));

    // Exactly one complete version per key in the new generation.
    assert_eq!(
        live_key_set(&snapshot),
        ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(String::from)
            .collect::<BTreeSet<_>>()
    );
    assert_eq!(snapshot.live_documents().count(), 5);
    let report = verify::verify_snapshot(&snapshot);
    assert!(
        report.is_valid(),
        "verification issues: {:?}",
        report.issues
    );

    // Queries see the winning version only.
    assert_eq!(search_keys(&snapshot, "zzalphaxyz"), vec!["a".to_owned()]);
    assert_eq!(search_keys(&snapshot, "qqnewterm"), vec!["e".to_owned()]);
    assert!(search_keys(&snapshot, "builds").is_empty()); // old a vocabulary gone
    assert_eq!(search_keys(&snapshot, "quick"), vec!["b".to_owned()]);

    let new_a = snapshot
        .live_documents()
        .find(|(_, _, doc)| doc.key == "a")
        .unwrap()
        .2;
    assert_eq!(
        field_text(new_a, "body"),
        "zzalphaxyz replaced body content"
    );
    assert_eq!(field_text(new_a, "title"), "Replaced Rust title");

    // Word-frequency statistics correspond to the new complete version.
    let term_stats = snapshot.term_stats();
    let stat = term_stats
        .get(&("body".to_owned(), "zzalphaxyz".to_owned()))
        .expect("term stat for new body term");
    assert_eq!(stat.total_frequency, 1);
    assert_eq!(stat.document_frequency, 1);
    assert_eq!(snapshot.term_frequency(Some("body"), "builds"), 0);

    // Search hit matched_terms and highlight byte ranges both point at the new
    // text (original UTF-8 offsets).
    let hits = snapshot.search(
        &Expr::field_term("body", "zzalphaxyz"),
        &SearchOptions {
            limit: usize::MAX,
            ..SearchOptions::default()
        },
    );
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(hit.key, "a");
    assert_eq!(hit.matched_terms.get("zzalphaxyz"), Some(&1u32));
    assert_eq!(hit.highlights.len(), 1);
    let highlight = &hit.highlights[0];
    assert_eq!(highlight.field, "body");
    let source = field_text(new_a, "body");
    assert_eq!(
        &source[highlight.range.start as usize..highlight.range.end as usize],
        "zzalphaxyz"
    );

    // The slow independent oracle agrees with every representative query.
    for query in [
        "zzalphaxyz",
        "qqnewterm",
        "builds",
        "quick",
        "body:\"zzalphaxyz replaced\"",
        "zzalphaxyz OR qqnewterm",
        "quick AND NOT red",
    ] {
        let expr = QueryParser::default().parse(query).unwrap();
        verify::compare_query(&snapshot, &expr)
            .unwrap_or_else(|err| panic!("oracle mismatch for {query}: {err}"));
    }

    // Old snapshot is unaffected by the commit: old query results, frequencies
    // and highlighted source ranges still describe the old version.
    assert_eq!(search_keys(&old_snapshot, "builds"), vec!["a".to_owned()]);
    assert_eq!(search_keys(&old_snapshot, "quick"), vec!["a", "b"]);
    let old_hits = old_snapshot.search(
        &Expr::field_term("body", "builds"),
        &SearchOptions::default(),
    );
    let old_hit = old_hits.into_iter().find(|h| h.key == "a").unwrap();
    let old_highlight = &old_hit.highlights[0];
    let old_source = field_text(old_a, "body");
    assert_eq!(
        &old_source[old_highlight.range.start as usize..old_highlight.range.end as usize],
        "builds"
    );

    // Persisted manifest carries the supersession marker; reopen reproduces the
    // winning complete version for query, stats and highlights.
    let manifest_path = temp
        .path
        .join("manifests")
        .join(format!("manifest-{:020}.txt", new_generation));
    let manifest_text = std::fs::read_to_string(&manifest_path).unwrap();
    assert!(
        manifest_text.contains("superseded\t1\t61"),
        "manifest missing supersession marker: {manifest_text}"
    );

    drop(old_snapshot);
    drop(snapshot);
    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), new_generation);
    let reopened_snapshot = reopened.snapshot();
    assert_eq!(reopened_snapshot.live_documents().count(), 5);
    assert_eq!(
        live_key_set(&reopened_snapshot),
        ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(String::from)
            .collect::<BTreeSet<_>>()
    );
    assert_eq!(
        search_keys(&reopened_snapshot, "zzalphaxyz"),
        vec!["a".to_owned()]
    );
    assert!(search_keys(&reopened_snapshot, "builds").is_empty());
    assert_eq!(
        reopened_snapshot.term_frequency(Some("body"), "zzalphaxyz"),
        1
    );
    let reopened_hits = reopened_snapshot.search(
        &Expr::field_term("body", "zzalphaxyz"),
        &SearchOptions::default(),
    );
    let reopened_hit = reopened_hits.into_iter().next().unwrap();
    let reopened_doc = reopened_snapshot
        .live_documents()
        .find(|(_, _, doc)| doc.key == "a")
        .unwrap()
        .2;
    let reopened_source = field_text(reopened_doc, "body");
    let range = reopened_hit.highlights[0].range;
    assert_eq!(
        &reopened_source[range.start as usize..range.end as usize],
        "zzalphaxyz"
    );
    assert!(verify::verify_snapshot(&reopened_snapshot).is_valid());
}

#[test]
fn duplicate_keys_and_illegal_fields_fail_the_whole_batch_without_advance() {
    let (temp, catalog) = common::populated("stable-invalid");
    let before_generation = catalog.generation();
    let before_next_id = catalog.snapshot().manifest().next_segment_id;
    let writer = IndexWriter::new(catalog.clone());

    // Duplicate key inside the batch (even though one copy targets a live key).
    let mut duplicate = DocumentBatch::new();
    duplicate.push(common::doc("a", "one title", "one body"));
    duplicate.push(common::doc("a", "two title", "two body"));
    assert!(writer.upsert(duplicate).is_err());

    // Duplicate key among brand-new documents.
    let duplicate_new = vec![
        Document::new("zz", vec![Field::new("title", "x")]),
        Document::new("zz", vec![Field::new("title", "y")]),
    ];
    assert!(catalog.upsert_documents(duplicate_new).is_err());

    // Empty stable key.
    assert!(
        catalog
            .upsert_documents(vec![Document::new("", vec![Field::new("t", "body")])])
            .is_err()
    );

    // Empty field name.
    assert!(
        catalog
            .upsert_documents(vec![Document::new("k1", vec![Field::new("", "body")])])
            .is_err()
    );

    // Duplicate field name inside one document.
    assert!(
        catalog
            .upsert_documents(vec![Document::new(
                "k2",
                vec![Field::new("title", "a"), Field::new("title", "b")]
            )])
            .is_err()
    );

    // Empty batch.
    assert!(catalog.upsert_documents(Vec::new()).is_err());

    // Nothing advanced and no partial writes happened.
    assert_eq!(catalog.generation(), before_generation);
    assert_eq!(
        catalog.snapshot().manifest().next_segment_id,
        before_next_id
    );
    let snapshot = catalog.snapshot();
    assert_eq!(snapshot.live_documents().count(), 4);
    assert!(!snapshot.visible_keys().contains("zz"));
    assert!(!snapshot.visible_keys().contains("k1"));
    assert!(!snapshot.visible_keys().contains("k2"));
    assert_eq!(search_keys(&snapshot, "builds"), vec!["a".to_owned()]);

    let mut segment_files = std::fs::read_dir(temp.path.join("segments"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    segment_files.sort();
    assert_eq!(
        segment_files,
        vec![format!("seg-{:020}.slx", 1), format!("seg-{:020}.slx", 2),]
    );

    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), before_generation);
    assert_eq!(reopened.snapshot().live_documents().count(), 4);
}

#[test]
fn pre_commit_faults_roll_back_generation_and_segment_number() {
    for fault in [
        FaultPoint::AfterSegmentSync,
        FaultPoint::BeforeManifestRename,
    ] {
        let label = format!("rollback-{fault:?}");
        let (temp, catalog) = common::populated(&label);
        let before_generation = catalog.generation();
        let before_next_id = catalog.snapshot().manifest().next_segment_id;

        let batch = vec![
            common::doc("a", "Fault replacement", "zzfaultalpha replacing old a"),
            common::doc("f", "Fault insertion", "zzfaultnew fresh doc"),
        ];
        let result = catalog.upsert_documents_with_fault(batch, fault);
        assert!(
            matches!(result, Err(CatalogError::Injected(_))),
            "{fault:?}: expected injected fault, got {result:?}"
        );

        // The failed batch advanced neither the generation nor the next segment
        // number, in memory or (after reopen) on disk.
        assert_eq!(catalog.generation(), before_generation);
        assert_eq!(
            catalog.snapshot().manifest().next_segment_id,
            before_next_id
        );
        let snapshot = catalog.snapshot();
        assert_eq!(snapshot.live_documents().count(), 4);
        assert!(search_keys(&snapshot, "zzfaultalpha").is_empty());
        assert!(search_keys(&snapshot, "zzfaultnew").is_empty());
        assert_eq!(search_keys(&snapshot, "builds"), vec!["a".to_owned()]);
        // The unreferenced segment file may exist as an orphan but the manifest
        // still points only at the original segments.
        let manifest_ids: BTreeSet<_> = snapshot.manifest().segments.iter().map(|m| m.id).collect();
        assert_eq!(manifest_ids, BTreeSet::from([1, 2]));

        drop(catalog);
        let reopened = Catalog::open(&temp.path).unwrap();
        assert_eq!(reopened.generation(), before_generation);
        let reopened_snapshot = reopened.snapshot();
        assert_eq!(reopened_snapshot.live_documents().count(), 4);
        assert!(search_keys(&reopened_snapshot, "zzfaultalpha").is_empty());
        assert!(search_keys(&reopened_snapshot, "zzfaultnew").is_empty());
        assert_eq!(
            search_keys(&reopened_snapshot, "builds"),
            vec!["a".to_owned()]
        );
        assert!(verify::verify_snapshot(&reopened_snapshot).is_valid());
    }
}

#[test]
fn after_manifest_rename_is_the_commit_boundary_and_recovers_the_batch() {
    let (temp, catalog) = common::populated("fault-after-rename");
    let before_generation = catalog.generation();
    let result = catalog.upsert_documents_with_fault(
        vec![common::doc("a", "After rename", "zzafterrename winner")],
        FaultPoint::AfterManifestRename,
    );
    assert!(matches!(result, Err(CatalogError::Injected(_))));

    // The atomic manifest switch already happened: recovery must read the
    // published complete replacement (the fault simulates a stop right after
    // the commit point, matching the baseline fault boundary).
    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), before_generation + 1);
    let snapshot = reopened.snapshot();
    assert_eq!(snapshot.live_documents().count(), 4);
    assert_eq!(
        search_keys(&snapshot, "zzafterrename"),
        vec!["a".to_owned()]
    );
    assert!(search_keys(&snapshot, "builds").is_empty());
    assert!(verify::verify_snapshot(&snapshot).is_valid());
}

#[test]
fn stale_base_replacement_loses_to_concurrent_delete_and_publishes_nothing() {
    let (temp, catalog) = common::populated("cas-delete");
    let base = catalog.generation();

    IndexWriter::new(catalog.clone()).delete(["a"]).unwrap();
    assert_eq!(catalog.generation(), base + 1);

    let stale = catalog.upsert_documents_at(
        base,
        vec![common::doc(
            "a",
            "Stale replacement",
            "zzcasreplace must not win",
        )],
    );
    assert!(
        matches!(stale, Err(CatalogError::Conflict(_))),
        "got {stale:?}"
    );

    assert_eq!(catalog.generation(), base + 1);
    let snapshot = catalog.snapshot();
    assert!(!live_key_set(&snapshot).contains("a"));
    assert!(search_keys(&snapshot, "zzcasreplace").is_empty());

    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), base + 1);
    let reopened_snapshot = reopened.snapshot();
    assert!(!live_key_set(&reopened_snapshot).contains("a"));
    assert!(search_keys(&reopened_snapshot, "zzcasreplace").is_empty());
    assert!(verify::verify_snapshot(&reopened_snapshot).is_valid());
}

#[test]
fn two_replacement_batches_conflict_and_only_the_base_winner_publishes() {
    let (temp, catalog) = common::populated("cas-replace");
    let base = catalog.generation();

    let first = catalog.upsert_documents_at(
        base,
        vec![common::doc("a", "First replacement", "zzfirstwin version")],
    );
    assert_eq!(first.unwrap(), base + 1);

    let second = catalog.upsert_documents_at(
        base,
        vec![common::doc(
            "a",
            "Second replacement",
            "zzsecondlose version",
        )],
    );
    assert!(
        matches!(second, Err(CatalogError::Conflict(_))),
        "got {second:?}"
    );

    let snapshot = catalog.snapshot();
    assert_eq!(search_keys(&snapshot, "zzfirstwin"), vec!["a".to_owned()]);
    assert!(search_keys(&snapshot, "zzsecondlose").is_empty());
    assert_eq!(live_key_set(&snapshot).len(), 4);
    assert!(verify::verify_snapshot(&snapshot).is_valid());

    drop(snapshot);
    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    let reopened_snapshot = reopened.snapshot();
    assert_eq!(
        search_keys(&reopened_snapshot, "zzfirstwin"),
        vec!["a".to_owned()]
    );
    assert!(search_keys(&reopened_snapshot, "zzsecondlose").is_empty());
    let doc_a = reopened_snapshot
        .live_documents()
        .find(|(_, _, doc)| doc.key == "a")
        .unwrap()
        .2;
    assert!(field_text(doc_a, "body").contains("zzfirstwin"));
    assert!(verify::verify_snapshot(&reopened_snapshot).is_valid());
}

#[test]
fn racing_replace_and_delete_always_leave_one_coherent_winner_after_reopen() {
    for iteration in 0..16 {
        let label = format!("race-rd-{iteration}");
        let (temp, catalog) = common::populated(&label);
        let replace_catalog = catalog.clone();
        let delete_catalog = catalog.clone();

        let replace_handle = std::thread::spawn(move || {
            replace_catalog.upsert_documents(vec![common::doc(
                "a",
                "Race replacement",
                "zzracewinner coherent body",
            )])
        });
        let delete_handle = std::thread::spawn(move || delete_catalog.delete_keys(["a"]));

        let replace_result = replace_handle.join().unwrap();
        let delete_result = delete_handle.join().unwrap();
        assert!(
            replace_result.is_ok() || matches!(replace_result, Err(CatalogError::Conflict(_))),
            "iteration {iteration}: replace result {replace_result:?}"
        );
        assert!(
            delete_result.is_ok(),
            "iteration {iteration}: {delete_result:?}"
        );

        drop(catalog);
        let reopened = Catalog::open(&temp.path).unwrap();
        let snapshot = reopened.snapshot();

        let report = verify::verify_snapshot(&snapshot);
        assert!(
            report.is_valid(),
            "iteration {iteration} verification issues: {:?}",
            report.issues
        );

        let visible_keys: Vec<String> = snapshot
            .live_documents()
            .map(|(_, _, doc)| doc.key.clone())
            .collect();
        let unique: BTreeSet<_> = visible_keys.iter().cloned().collect();
        assert_eq!(
            visible_keys.len(),
            unique.len(),
            "iteration {iteration}: duplicate visible keys {visible_keys:?}"
        );

        let replacement_visible = unique.contains("a")
            && snapshot.live_documents().any(|(_, _, doc)| {
                doc.key == "a" && field_text(doc, "body").contains("zzracewinner")
            });
        let new_term_hits = search_keys(&snapshot, "zzracewinner");
        let old_term_hits = search_keys(&snapshot, "builds");

        if replacement_visible {
            // Replace won (including delete-then-upsert linearization).
            assert_eq!(new_term_hits, vec!["a".to_owned()], "iter {iteration}");
            assert!(old_term_hits.is_empty(), "iter {iteration}");
        } else {
            // Delete won.
            assert!(
                !unique.contains("a"),
                "iter {iteration}: a visible with wrong content"
            );
            assert!(new_term_hits.is_empty(), "iter {iteration}");
            assert!(old_term_hits.is_empty(), "iter {iteration}");
        }

        // Highlight ranges must slice into the winning document's source.
        let expr = QueryParser::default().parse("zzracewinner").unwrap();
        for hit in snapshot.search(
            &expr,
            &SearchOptions {
                limit: usize::MAX,
                ..SearchOptions::default()
            },
        ) {
            let doc = snapshot
                .live_documents()
                .find(|(_, _, d)| d.key == hit.key)
                .unwrap()
                .2;
            let source = field_text(doc, "body");
            for highlight in &hit.highlights {
                assert_eq!(
                    &source[highlight.range.start as usize..highlight.range.end as usize],
                    "zzracewinner",
                    "iteration {iteration}"
                );
            }
        }
    }
}

#[test]
fn racing_replace_batches_leave_exactly_one_winning_version_after_reopen() {
    for iteration in 0..16 {
        let label = format!("race-rr-{iteration}");
        let (temp, catalog) = common::populated(&label);
        let catalog_a = catalog.clone();
        let catalog_b = catalog.clone();

        let handle_a = std::thread::spawn(move || {
            catalog_a.upsert_documents(vec![common::doc(
                "a",
                "Replacement A",
                "zzrrwinneralpha version A",
            )])
        });
        let handle_b = std::thread::spawn(move || {
            catalog_b.upsert_documents(vec![common::doc(
                "a",
                "Replacement B",
                "zzrrwinnerbeta version B",
            )])
        });
        let result_a = handle_a.join().unwrap();
        let result_b = handle_b.join().unwrap();
        assert!(result_a.is_ok(), "iter {iteration}: A {result_a:?}");
        assert!(result_b.is_ok(), "iter {iteration}: B {result_b:?}");

        drop(catalog);
        let reopened = Catalog::open(&temp.path).unwrap();
        let snapshot = reopened.snapshot();
        assert!(
            verify::verify_snapshot(&snapshot).is_valid(),
            "iter {iteration}: {:?}",
            verify::verify_snapshot(&snapshot).issues
        );

        let hits_a = search_keys(&snapshot, "zzrrwinneralpha");
        let hits_b = search_keys(&snapshot, "zzrrwinnerbeta");
        assert_eq!(
            hits_a.len() + hits_b.len(),
            1,
            "iter {iteration}: A={hits_a:?} B={hits_b:?}"
        );
        let winner_term = if hits_a.len() == 1 {
            assert_eq!(hits_a, vec!["a".to_owned()]);
            "zzrrwinneralpha"
        } else {
            assert_eq!(hits_b, vec!["a".to_owned()]);
            "zzrrwinnerbeta"
        };

        let doc_a = snapshot
            .live_documents()
            .find(|(_, _, doc)| doc.key == "a")
            .unwrap()
            .2;
        let body = field_text(doc_a, "body");
        assert!(body.contains(winner_term), "iter {iteration}: body={body}");
        // The losing complete version must have no visible trace in stats.
        let loser_term = if winner_term == "zzrrwinneralpha" {
            "zzrrwinnerbeta"
        } else {
            "zzrrwinneralpha"
        };
        assert_eq!(snapshot.term_frequency(Some("body"), loser_term), 0);

        // Highlight of the winning term slices the winning document source.
        let expr = QueryParser::default().parse(winner_term).unwrap();
        let hit = snapshot
            .search(&expr, &SearchOptions::default())
            .into_iter()
            .find(|h| h.key == "a")
            .unwrap();
        let range = hit.highlights[0].range;
        assert_eq!(&body[range.start as usize..range.end as usize], winner_term);
    }
}

#[test]
fn concurrent_distinct_batches_serialize_without_lost_or_duplicate_versions() {
    let (temp, catalog) = common::populated("stress-distinct");
    const THREADS: usize = 8;
    const BATCHES_PER_THREAD: usize = 12;

    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let catalog = catalog.clone();
            scope.spawn(move || {
                for batch_index in 0..BATCHES_PER_THREAD {
                    let key = format!("stress-{thread}-{batch_index}");
                    let term = format!("zzstress{thread}x{batch_index}");
                    let batch = DocumentBatch::from_documents(vec![common::doc(
                        &key,
                        &format!("Stress {thread}/{batch_index}"),
                        &format!("{term} stress body"),
                    )]);
                    catalog
                        .upsert_batch(batch)
                        .unwrap_or_else(|err| panic!("batch {key} failed: {err}"));
                }
            });
        }
    });

    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    let snapshot = reopened.snapshot();
    let expected_count = 4 + THREADS * BATCHES_PER_THREAD;
    assert_eq!(snapshot.live_documents().count(), expected_count);
    let keys = live_key_set(&snapshot);
    assert_eq!(keys.len(), expected_count);
    assert!(verify::verify_snapshot(&snapshot).is_valid());

    // Every concurrent batch's complete version is queryable after reopen.
    for thread in 0..THREADS {
        for batch_index in 0..BATCHES_PER_THREAD {
            let term = format!("zzstress{thread}x{batch_index}");
            let expected_key = format!("stress-{thread}-{batch_index}");
            assert_eq!(
                search_keys(&snapshot, &term),
                vec![expected_key],
                "missing winner for {term}"
            );
        }
    }

    // The independent oracle agrees for the All expression.
    verify::compare_query(&snapshot, &Expr::All).unwrap();
}

#[test]
fn replace_then_merge_rewrites_the_winning_version_and_survives_gc_and_reopen() {
    let (temp, catalog) = common::populated("replace-merge");
    let writer = IndexWriter::new(catalog.clone());
    let mut batch = DocumentBatch::new();
    batch.push(common::doc(
        "a",
        "Merged replacement",
        "zzmergewin fox stays stable after compaction",
    ));
    batch.push(common::doc(
        "e",
        "Merge insertion",
        "zzmergeadd rides along",
    ));
    writer.upsert(batch).unwrap();

    let merger = segmentlex::merge::Merger::new(catalog.clone());
    let plan = merger.plan_all().expect("at least two segments");
    assert_eq!(plan.inputs, BTreeSet::from([1, 2, 3]));
    assert_eq!(plan.expected_live_documents, 5);
    let receipt = merger.execute(plan).unwrap();
    assert_eq!(receipt.live_documents, 5);
    assert_eq!(receipt.output_segment, 4);
    assert_eq!(receipt.retired_segments, BTreeSet::from([1, 2, 3]));

    {
        let snapshot = catalog.snapshot();
        assert_eq!(snapshot.segment_count(), 1);
        assert_eq!(snapshot.live_documents().count(), 5);
        assert_eq!(search_keys(&snapshot, "zzmergewin"), vec!["a".to_owned()]);
        assert_eq!(search_keys(&snapshot, "zzmergeadd"), vec!["e".to_owned()]);
        assert!(search_keys(&snapshot, "builds").is_empty());
        assert!(verify::verify_snapshot(&snapshot).is_valid());
    }

    // No snapshot leases remain: retired segments (including the pre-replace
    // segment holding the old `a`) are garbage collected.
    let removed = catalog.collect_garbage().unwrap();
    let removed_names: BTreeSet<_> = removed
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(removed_names.contains(&format!("seg-{:020}.slx", 1)));
    assert!(removed_names.contains(&format!("seg-{:020}.slx", 2)));
    assert!(removed_names.contains(&format!("seg-{:020}.slx", 3)));
    assert!(!removed_names.contains(&format!("seg-{:020}.slx", 4)));

    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    let snapshot = reopened.snapshot();
    assert_eq!(snapshot.segment_count(), 1);
    assert_eq!(snapshot.live_documents().count(), 5);
    assert_eq!(search_keys(&snapshot, "zzmergewin"), vec!["a".to_owned()]);
    assert_eq!(search_keys(&snapshot, "zzmergeadd"), vec!["e".to_owned()]);
    assert!(search_keys(&snapshot, "builds").is_empty());
    let doc_a = snapshot
        .live_documents()
        .find(|(_, _, doc)| doc.key == "a")
        .unwrap()
        .2;
    assert!(field_text(doc_a, "body").starts_with("zzmergewin"));
    assert!(verify::verify_snapshot(&snapshot).is_valid());
}

#[test]
fn matched_terms_and_term_stats_count_only_the_replaced_version() {
    let (temp, catalog) = common::populated("freq-replace");
    // Replace `a` with a document where `fox` occurs three times in body and
    // once in title; the old version's frequency must disappear entirely.
    let batch = vec![Document::new(
        "a",
        vec![
            Field::new("title", "Fox Fox title"),
            Field::new("body", "fox fox quick fox"),
        ],
    )];
    catalog.upsert_documents(batch).unwrap();

    let snapshot = catalog.snapshot();
    let hits = snapshot.search(
        &Expr::term("fox"),
        &SearchOptions {
            limit: usize::MAX,
            ..SearchOptions::default()
        },
    );
    let hit_a = hits.into_iter().find(|h| h.key == "a").unwrap();
    // title contributes 2? "Fox Fox title" → two fox tokens; body three.
    assert_eq!(hit_a.matched_terms.get("fox"), Some(&5u32));

    // body fox: a-new 3 + b 1 + c 1 = 5 total, df 3 (a,b,c).
    let term_stats = snapshot.term_stats();
    let body_fox = term_stats
        .get(&("body".to_owned(), "fox".to_owned()))
        .unwrap();
    assert_eq!(body_fox.total_frequency, 5);
    assert_eq!(body_fox.document_frequency, 3);
    // title fox: only the replaced a title contributes two tokens.
    let title_fox = term_stats
        .get(&("title".to_owned(), "fox".to_owned()))
        .unwrap();
    assert_eq!(title_fox.total_frequency, 2);
    assert_eq!(title_fox.document_frequency, 1);

    // Old distinctive term from a's previous body is gone from statistics.
    assert_eq!(snapshot.term_frequency(None, "builds"), 0);

    // Reopen keeps the same frequency picture.
    drop(snapshot);
    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    let reopened_snapshot = reopened.snapshot();
    assert_eq!(reopened_snapshot.term_frequency(Some("body"), "fox"), 5);
    assert_eq!(reopened_snapshot.term_frequency(Some("title"), "fox"), 2);
    let reopened_hits = reopened_snapshot.search(&Expr::term("fox"), &SearchOptions::default());
    let reopened_a = reopened_hits.into_iter().find(|h| h.key == "a").unwrap();
    assert_eq!(reopened_a.matched_terms.get("fox"), Some(&5u32));
}

#[test]
fn cli_upsert_tsv_mixes_keys_and_reopens_per_invocation() {
    let temp = common::TempIndex::new("cli-upsert");
    let index = temp.path.clone();

    let demo = Command::new(env!("CARGO_BIN_EXE_segmentlex"))
        .arg("demo")
        .arg(&index)
        .output()
        .unwrap();
    assert!(
        demo.status.success(),
        "demo failed: {}",
        String::from_utf8_lossy(&demo.stderr)
    );

    let tsv_path = temp.path.join("mixed.tsv");
    std::fs::write(
        &tsv_path,
        "doc-a\ttitle\tCLI replaced title\n\
         doc-a\tbody\tzzclireplace body term here\n\
         doc-e\ttitle\tCLI new key title\n\
         doc-e\tbody\tzzclinew body text\n",
    )
    .unwrap();

    let upsert = Command::new(env!("CARGO_BIN_EXE_segmentlex"))
        .arg("upsert")
        .arg(&index)
        .arg(&tsv_path)
        .output()
        .unwrap();
    assert!(
        upsert.status.success(),
        "upsert failed: {}",
        String::from_utf8_lossy(&upsert.stderr)
    );
    let upsert_stdout = String::from_utf8_lossy(&upsert.stdout);
    assert!(
        upsert_stdout.contains("generation=4"),
        "stdout: {upsert_stdout}"
    );

    let query_replace = Command::new(env!("CARGO_BIN_EXE_segmentlex"))
        .arg("query")
        .arg(&index)
        .arg("zzclireplace")
        .output()
        .unwrap();
    assert!(query_replace.status.success());
    assert!(String::from_utf8_lossy(&query_replace.stdout).contains("doc-a"));

    let query_old = Command::new(env!("CARGO_BIN_EXE_segmentlex"))
        .arg("query")
        .arg(&index)
        .arg("builds")
        .output()
        .unwrap();
    assert!(query_old.status.success());
    assert!(
        String::from_utf8_lossy(&query_old.stdout).trim().is_empty(),
        "old version term still queryable: {}",
        String::from_utf8_lossy(&query_old.stdout)
    );

    let stats = Command::new(env!("CARGO_BIN_EXE_segmentlex"))
        .arg("stats")
        .arg(&index)
        .output()
        .unwrap();
    assert!(
        stats.status.success(),
        "stats failed: {}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let stats_stdout = String::from_utf8_lossy(&stats.stdout);
    assert!(
        stats_stdout.contains("term\tbody\tzzclireplace\ttf=1\tdf=1"),
        "stats stdout: {stats_stdout}"
    );
    // The demo seeds doc-a/doc-b/doc-c (3); replacing doc-a keeps one key and
    // adding doc-e brings the visible total to 4.
    assert!(stats_stdout.contains("live_documents=4"));
}

#[test]
fn familiar_commit_entry_point_accepts_mixed_batch_and_strict_keeps_add_only() {
    let (_temp, catalog) = common::populated("commit-mixed");
    let writer = IndexWriter::new(catalog.clone());
    let before = catalog.generation();

    // The long-standing DocumentBatch + IndexWriter::commit path now performs
    // stable-key upsert, so one batch can replace `a` and add `f`.
    let mut mixed = DocumentBatch::new();
    mixed.push(common::doc("a", "Commit replaced", "zzcommitreplace body"));
    mixed.push(common::doc("f", "Commit added", "zzcommitadd body"));
    let generation = writer.commit(mixed).unwrap();
    assert_eq!(generation, before + 1);
    let snapshot = catalog.snapshot();
    assert_eq!(
        search_keys(&snapshot, "zzcommitreplace"),
        vec!["a".to_owned()]
    );
    assert_eq!(search_keys(&snapshot, "zzcommitadd"), vec!["f".to_owned()]);
    assert!(search_keys(&snapshot, "builds").is_empty());
    assert_eq!(snapshot.live_documents().count(), 5);

    // The explicit strict entry point preserves the original add-only contract.
    let strict_existing = DocumentBatch::from_documents(vec![common::doc(
        "b",
        "strict must reject",
        "zzstrict should not publish",
    )]);
    assert!(matches!(
        writer.commit_strict(strict_existing),
        Err(CatalogError::Conflict(_))
    ));
    let strict_new = DocumentBatch::from_documents(vec![common::doc(
        "g",
        "strict allows new",
        "zzstrictnew body",
    )]);
    assert!(writer.commit_strict(strict_new).is_ok());
    let snapshot = catalog.snapshot();
    // The rejected strict batch never indexed its distinctive token.
    assert!(search_keys(&snapshot, "zzstrict").is_empty());
    assert_eq!(search_keys(&snapshot, "zzstrictnew"), vec!["g".to_owned()]);

    // Catalog-level strict variant behaves the same way.
    assert!(matches!(
        catalog.add_documents_strict(vec![common::doc("a", "x", "y")]),
        Err(CatalogError::Conflict(_))
    ));
    assert!(
        catalog
            .add_documents_strict(vec![common::doc(
                "h",
                "catalog strict new",
                "zzcatalogstrict"
            )])
            .is_ok()
    );
}

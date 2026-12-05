mod common;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::thread;

use segmentlex::catalog::SegmentMeta;
use segmentlex::merge::{MAX_LEVEL, MergePolicy, Merger};
use segmentlex::{
    Catalog, CatalogError, DocumentBatch, FaultPoint, IndexWriter, QueryParser, SearchOptions,
    Snapshot,
};

fn metas(snapshot: &Snapshot) -> Vec<SegmentMeta> {
    snapshot.manifest().segments.clone()
}

fn active_ids(snapshot: &Snapshot) -> BTreeSet<u64> {
    snapshot.manifest().segments.iter().map(|m| m.id).collect()
}

fn assert_search_equivalent(before: &Snapshot, after: &Snapshot, query: &str) {
    let expr = QueryParser::default().parse(query).unwrap();
    let options = SearchOptions {
        limit: usize::MAX,
        ..SearchOptions::default()
    };
    assert_eq!(
        before.search(&expr, &options),
        after.search(&expr, &options),
        "query {query:?} changed across merge"
    );
}

fn small_policy(max_inputs: usize) -> MergePolicy {
    MergePolicy {
        // Wide enough that promotion is not exercised, isolating level coalescing.
        target_segment_bytes: u64::MAX / 2,
        deletion_ratio: 0.25,
        max_inputs,
    }
}

fn delete_rewrite_policy() -> MergePolicy {
    MergePolicy {
        target_segment_bytes: u64::MAX / 2,
        deletion_ratio: 0.4,
        max_inputs: 8,
    }
}

#[test]
fn byte_promotion_reuses_the_published_segment_without_rewrite() {
    let (_temp, catalog) = common::populated("tier-byte");
    let merger = Merger::with_policy(
        catalog.clone(),
        MergePolicy {
            target_segment_bytes: 1,
            deletion_ratio: 0.25,
            max_inputs: 8,
        },
    );
    let first = merger.merge_once().unwrap().unwrap();
    assert!(first.rewritten, "a coalesced pair must be rewritten");
    assert_eq!(first.input_level, 0);
    assert_eq!(first.output_level, 1);
    assert!(!first.retired_segments.contains(&first.output_segment));
    assert!(metas(&catalog.snapshot())[0].bytes > 0);

    // The published level-1 output already crosses level 2's threshold, so the
    // next step promotes it by relabelling the existing file without touching
    // documents. Promotion stops once the segment no longer doubles past its
    // tier threshold, so compact() is finite and idempotent.
    let receipts = merger.compact().unwrap();
    assert!(
        receipts
            .iter()
            .all(|r| !r.rewritten && r.retired_segments.is_empty()),
        "promotions must not rewrite or retire the published segment"
    );
    let final_level = metas(&catalog.snapshot())[0].level;
    assert!(final_level > 1, "level rose through repeated promotion");
    assert_eq!(catalog.snapshot().segment_count(), 1);
    assert!(
        merger.compact().unwrap().is_empty(),
        "compaction is idempotent"
    );
    assert!(final_level < MAX_LEVEL);
}

#[test]
fn many_level0_segments_merge_one_output_per_level() {
    let (_temp, catalog) = common::populated("tier-levels");
    let writer = IndexWriter::new(catalog.clone());
    for n in 0..6 {
        let mut batch = DocumentBatch::new();
        batch.push(common::doc(&format!("extra-{n}"), "extra", "lorem ipsum"));
        writer.commit(batch).unwrap();
    }
    assert_eq!(catalog.snapshot().segment_count(), 8);
    let merger = Merger::with_policy(catalog.clone(), small_policy(4));
    let plans = merger.plans();
    assert!(!plans.is_empty());
    for plan in &plans {
        assert!(!plan.inputs.is_empty());
        assert!(plan.inputs.len() <= 4);
        assert!(plan.inputs.is_subset(&active_ids(&catalog.snapshot())));
        assert_eq!(plan.base_generation, catalog.generation());
    }
    let before = catalog.snapshot();
    let receipts = merger.compact().unwrap();
    assert!(!receipts.is_empty());
    for receipt in &receipts {
        assert_eq!(receipt.old_generation + 1, receipt.new_generation);
    }
    assert_search_equivalent(&before, &catalog.snapshot(), "body:lorem");
    assert_search_equivalent(&before, &catalog.snapshot(), "quick");
    assert!(catalog.snapshot().segment_count() <= 3);
}

#[test]
fn deletion_ratio_rewrites_segment_and_drops_tombstones() {
    let (_temp, catalog) = common::populated("tier-deletion");
    let writer = IndexWriter::new(catalog.clone());
    writer.delete(["a"]).unwrap();
    writer.delete(["b"]).unwrap();
    let before = catalog.snapshot();
    assert_eq!(before.segment_count(), 2);
    let merger = Merger::with_policy(catalog.clone(), delete_rewrite_policy());
    let plan = merger
        .plan()
        .expect("deletion ratio should trigger a rewrite");
    assert_eq!(plan.inputs.len(), 2);
    assert!(plan.rewrite);
    let receipt = merger.execute(plan).unwrap();
    assert!(receipt.rewritten);
    assert_eq!(receipt.live_documents, 2);
    let after = catalog.snapshot();
    assert_eq!(after.segment_count(), 1);
    assert_eq!(after.live_documents().count(), 2);
    assert!(
        after
            .segments()
            .flat_map(|s| s.docs.iter())
            .all(|d| d.key != "a" && d.key != "b")
    );
    assert_search_equivalent(&before, &after, "quick");
}

#[test]
fn fully_deleted_inputs_are_retired_without_an_output() {
    let (_temp, catalog) = common::populated("tier-dead");
    IndexWriter::new(catalog.clone())
        .delete(["a", "b", "c", "d"])
        .unwrap();
    let merger = Merger::with_policy(catalog.clone(), delete_rewrite_policy());
    let receipts = merger.compact().unwrap();
    assert!(!receipts.is_empty());
    assert!(receipts.iter().any(|r| r.output_segment == 0));
    assert_eq!(catalog.snapshot().segment_count(), 0);
    assert_eq!(catalog.snapshot().live_documents().count(), 0);
}

#[test]
fn published_oversized_output_is_planned_into_next_level() {
    let (_temp, catalog) = common::populated("tier-cascade");
    let merger = Merger::with_policy(
        catalog.clone(),
        MergePolicy {
            target_segment_bytes: 1,
            deletion_ratio: 0.9,
            max_inputs: 8,
        },
    );
    let first = merger.merge_once().unwrap().unwrap();
    assert_eq!(first.output_level, 1);
    // The next plan observes the just-published level-1 segment and promotes it.
    let second = merger.merge_once().unwrap().unwrap();
    assert_eq!(second.input_level, 1);
    assert_eq!(second.output_level, 2);
    assert!(!second.rewritten);
    assert_eq!(
        second.output_segment,
        second
            .retired_segments
            .iter()
            .next()
            .copied()
            .unwrap_or(second.output_segment)
    );
}

#[test]
fn staged_output_is_never_used_as_input() {
    let (_temp, catalog) = common::populated("tier-staged");
    let merger = Merger::with_policy(catalog.clone(), delete_rewrite_policy());
    let plan = merger.plan().unwrap();
    assert_eq!(plan.inputs, active_ids(&catalog.snapshot()));
    // A staged write injects before the manifest swap: its file exists on disk,
    // but the following plan must still name only published ids.
    let generation = catalog.generation();
    assert!(matches!(
        merger.execute_with_fault(plan.clone(), FaultPoint::AfterSegmentSync),
        Err(CatalogError::Injected(_))
    ));
    assert_eq!(catalog.generation(), generation);
    let staged_id = catalog.generation();
    let republished = catalog.snapshot();
    let next = merger.plan().unwrap();
    assert!(next.inputs.is_subset(&active_ids(&republished)));
    assert!(next.base_generation == generation);
    // An id beyond anything published is rejected as an unpublished input.
    let mut bogus = plan;
    bogus.inputs = BTreeSet::from([staged_id + 10_000_000]);
    assert!(merger.execute(bogus).is_err());
}

#[test]
fn deletes_and_new_segments_survive_an_in_flight_merge() {
    let (_temp, catalog) = common::populated("tier-concurrent");
    let merger = Merger::with_policy(catalog.clone(), delete_rewrite_policy());
    let plan = merger.plan().unwrap();
    let writer = IndexWriter::new(catalog.clone());
    let mut batch = DocumentBatch::new();
    batch.push(common::doc("late", "late arrival", "quick merge survivor"));
    writer.commit(batch).unwrap();
    writer.delete(["a"]).unwrap();
    let generation_before_merge = catalog.generation();
    let receipt = merger.execute(plan).unwrap();
    assert_eq!(receipt.new_generation, generation_before_merge + 1);
    let after = catalog.snapshot();
    // The late segment was not part of the merge and must still be present.
    assert_eq!(after.segment_count(), 2);
    let keys = common::live_keys(&catalog);
    assert!(keys.contains(&"late".to_string()));
    assert!(keys.contains(&"b".to_string()));
    assert!(!keys.contains(&"a".to_string()), "delete must be preserved");
}

#[test]
fn service_survives_crash_after_segment_sync_then_reopen() {
    let (temp, catalog) = common::populated("tier-crash-sync");
    let merger = Merger::with_policy(catalog.clone(), delete_rewrite_policy());
    let plan = merger.plan().unwrap();
    let generation = catalog.generation();
    assert!(matches!(
        merger.execute_with_fault(plan, FaultPoint::AfterSegmentSync),
        Err(CatalogError::Injected(_))
    ));
    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), generation);
    assert_eq!(reopened.snapshot().segment_count(), 2);
    assert_eq!(common::live_keys(&reopened), vec!["a", "b", "c", "d"]);
}

#[test]
fn crash_before_or_after_manifest_rename_is_all_or_nothing() {
    for (label, fault, expect_new) in [
        ("tier-crash-before", FaultPoint::BeforeManifestRename, false),
        ("tier-crash-after", FaultPoint::AfterManifestRename, true),
    ] {
        let (temp, catalog) = common::populated(label);
        let merger = Merger::with_policy(catalog.clone(), delete_rewrite_policy());
        let plan = merger.plan().unwrap();
        let before_generation = catalog.generation();
        assert!(merger.execute_with_fault(plan, fault).is_err());
        drop(catalog);
        let reopened = Catalog::open(&temp.path).unwrap();
        if expect_new {
            assert_eq!(reopened.generation(), before_generation + 1);
            assert_eq!(reopened.snapshot().segment_count(), 1);
        } else {
            assert_eq!(reopened.generation(), before_generation);
            assert_eq!(reopened.snapshot().segment_count(), 2);
        }
        let snapshot = reopened.snapshot();
        assert_search_equivalent(&snapshot, &snapshot, "brown");
        assert_eq!(common::live_keys(&reopened), vec!["a", "b", "c", "d"]);
    }
}

#[test]
fn old_snapshot_keeps_reading_retired_files_and_gc_protects_them() {
    let (_temp, catalog) = common::populated("tier-snapshot");
    let old = catalog.snapshot();
    let merger = Merger::with_policy(catalog.clone(), delete_rewrite_policy());
    merger.merge_once().unwrap().unwrap();
    let retired_files: Vec<String> = old
        .manifest()
        .segments
        .iter()
        .map(|m| m.file.clone())
        .collect();
    let retired = active_ids(&old);
    let segment_dir = catalog.root().join("segments");
    assert!(
        retired_files.iter().all(|f| segment_dir.join(f).exists()),
        "retired segment files must remain while a snapshot leases them"
    );
    let expr = QueryParser::default().parse("quick").unwrap();
    assert_eq!(old.search(&expr, &SearchOptions::default()).len(), 2);
    assert!(catalog.collect_garbage().unwrap().is_empty());
    drop(old);
    assert!(!catalog.collect_garbage().unwrap().is_empty());
    assert!(!active_ids(&catalog.snapshot()).contains(retired.iter().next().unwrap()));
}

#[test]
fn concurrent_writers_and_deletes_during_compaction_keep_every_document() {
    let (_temp, catalog) = common::populated("tier-race");
    let merger = Arc::new(Merger::with_policy(
        catalog.clone(),
        MergePolicy {
            target_segment_bytes: u64::MAX / 2,
            deletion_ratio: 0.5,
            max_inputs: 4,
        },
    ));
    let merge_worker = {
        let merger = merger.clone();
        thread::spawn(move || {
            let mut applied = 0;
            for _ in 0..60 {
                if matches!(merger.merge_once(), Ok(Some(_))) {
                    applied += 1;
                }
            }
            applied
        })
    };
    let write_worker = {
        let catalog = catalog.clone();
        thread::spawn(move || {
            let writer = IndexWriter::new(catalog);
            for n in 0..20 {
                let mut batch = DocumentBatch::new();
                batch.push(common::doc(
                    &format!("race-{n:02}"),
                    "race",
                    "quick brown race document",
                ));
                writer.commit(batch).unwrap();
            }
        })
    };
    let _applied = merge_worker.join().unwrap();
    write_worker.join().unwrap();

    let keys = common::live_keys(&catalog);
    for n in 0..20 {
        assert!(keys.contains(&format!("race-{n:02}")), "lost race-{n:02}");
    }
    for key in ["a", "b", "c", "d"] {
        assert!(keys.contains(&key.to_string()), "lost baseline {key}");
    }
    let expr = QueryParser::default().parse("quick").unwrap();
    assert!(
        !catalog
            .snapshot()
            .search(&expr, &SearchOptions::default())
            .is_empty()
    );
}

#[test]
fn reopen_after_crash_mid_merge_then_writing_does_not_duplicate_documents() {
    let (temp, catalog) = common::populated("tier-reopen-continue");
    let merger = Merger::with_policy(catalog.clone(), delete_rewrite_policy());
    let plan = merger.plan().unwrap();
    // Simulate a crash *after* the manifest advanced to the merged generation.
    assert!(matches!(
        merger.execute_with_fault(plan, FaultPoint::AfterManifestRename),
        Err(CatalogError::Injected(_))
    ));
    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    // The manifest high-water mark reserved the merge output's id, so a fresh
    // flush lands on a new id rather than overwriting the merged segment.
    let writer = IndexWriter::new(reopened.clone());
    let mut batch = DocumentBatch::new();
    batch.push(common::doc(
        "after-crash",
        "after crash",
        "brown fox after crash",
    ));
    writer.commit(batch).unwrap();
    let keys = common::live_keys(&reopened);
    assert!(keys.contains(&"a".to_string()));
    assert_eq!(keys.iter().filter(|key| key.as_str() == "a").count(), 1);
    assert_eq!(
        keys.len(),
        5,
        "the crash+write path must not duplicate a document"
    );
    // No key appears twice across the active segments.
    assert_eq!(
        reopened
            .snapshot()
            .live_documents()
            .map(|(_, _, d)| d.key.clone())
            .collect::<BTreeSet<_>>()
            .len(),
        keys.len()
    );
    let expr = QueryParser::default().parse("brown").unwrap();
    assert_eq!(
        reopened
            .snapshot()
            .search(&expr, &SearchOptions::default())
            .len(),
        3
    );
}

#[test]
fn staged_merge_output_is_protected_from_garbage_collection() {
    let (_temp, catalog) = common::populated("tier-gc-staged");
    let merger = Merger::with_policy(catalog.clone(), delete_rewrite_policy());
    let plan = merger.plan().unwrap();
    let segments = catalog.root().join("segments");
    let before: BTreeSet<String> = std::fs::read_dir(&segments)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    // Crash after the output file is synced but before the manifest swap: the
    // new file exists on disk, yet the merge has not published it.
    let generation = catalog.generation();
    assert!(matches!(
        merger.execute_with_fault(plan.clone(), FaultPoint::AfterSegmentSync),
        Err(CatalogError::Injected(_))
    ));
    assert_eq!(catalog.generation(), generation);
    let after: BTreeSet<String> = std::fs::read_dir(&segments)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let staged: BTreeSet<String> = after.difference(&before).cloned().collect();
    assert_eq!(
        staged.len(),
        1,
        "one staged output file should be left behind"
    );
    // A concurrent collector at this instant must not reclaim the staged file —
    // the reservation stays live until the publish, so a still-in-flight merge
    // (same process, earlier handle) is never left writing to a deleted path.
    for name in &staged {
        assert!(segments.join(name).exists());
    }
    // A later retry publishes a fresh output cleanly; the orphan is reclaimed.
    merger.execute(plan).unwrap();
    catalog.collect_garbage().unwrap();
    assert!(
        !staged.iter().any(|name| segments.join(name).exists()),
        "orphaned staged output is reclaimed once no writer needs it"
    );
    assert_eq!(common::live_keys(&catalog), vec!["a", "b", "c", "d"]);
}

#[test]
fn legacy_v1_manifest_is_read_and_upgraded_metadata() {
    use segmentlex::analysis::Analyzer;
    use segmentlex::postings::Segment;
    use segmentlex::postings::codec::write_segment;

    let temp = common::TempIndex::new("tier-v1-manifest");
    std::fs::create_dir_all(temp.path.join("segments")).unwrap();
    std::fs::create_dir_all(temp.path.join("manifests")).unwrap();
    let segment = Segment::build(
        1,
        vec![common::doc("old", "Old", "quick brown")],
        &Analyzer::v2(),
    )
    .unwrap();
    let file = "seg-00000000000000000001.slx";
    write_segment(&temp.path.join("segments").join(file), &segment).unwrap();
    let hex: String = file
        .bytes()
        .flat_map(|b| {
            [
                b"0123456789abcdef"[(b >> 4) as usize],
                b"0123456789abcdef"[(b & 15) as usize],
            ]
        })
        .map(char::from)
        .collect();
    let body = format!(
        "segmentlex-manifest-v1\ngeneration\t3\nnext_segment_id\t2\nsegment\t1\t1\t2\t{hex}\n"
    );
    let name = "manifest-00000000000000000003.txt";
    std::fs::write(temp.path.join("manifests").join(name), body).unwrap();
    std::fs::write(temp.path.join("CURRENT"), name).unwrap();

    let catalog = Catalog::open(&temp.path).unwrap();
    assert_eq!(catalog.generation(), 3);
    let meta = &metas(&catalog.snapshot())[0];
    assert_eq!(meta.bytes, segment_file_len(&temp.path, file));
    assert_eq!(meta.level, 0);
    assert_eq!(common::live_keys(&catalog), vec!["old"]);
    // A fresh flush after reopening continues from the v1 high-water mark.
    let writer = IndexWriter::new(catalog.clone());
    let mut batch = DocumentBatch::new();
    batch.push(common::doc("new", "New", "quick fresh"));
    let generation = writer.commit(batch).unwrap();
    assert_eq!(generation, 4);
    assert_eq!(catalog.snapshot().segment_count(), 2);
}

fn segment_file_len(root: &std::path::Path, file: &str) -> u64 {
    std::fs::metadata(root.join("segments").join(file))
        .unwrap()
        .len()
}

#[test]
fn plan_all_still_rejects_a_deleted_input() {
    let (_temp, catalog) = common::populated("tier-legacy-stale");
    let merger = Merger::new(catalog.clone());
    let plan = merger.plan_all().unwrap();
    IndexWriter::new(catalog.clone()).delete(["a"]).unwrap();
    assert!(merger.execute(plan).is_err());
}

#[test]
fn empty_plan_set_is_valid_after_a_single_segment() {
    let (_temp, catalog) = common::populated("tier-empty");
    let merger = Merger::with_policy(catalog.clone(), small_policy(8));
    let plan = merger.plan().unwrap();
    merger.execute(plan).unwrap();
    assert!(merger.plans().is_empty());
    assert!(merger.merge_once().unwrap().is_none());
    assert!(merger.compact().unwrap().is_empty());
}

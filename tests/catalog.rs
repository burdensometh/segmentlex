mod common;
use segmentlex::merge::Merger;
use segmentlex::{Catalog, FaultPoint, IndexWriter, QueryParser, SearchOptions};

#[test]
fn snapshot_keeps_its_delete_view() {
    let (_temp, catalog) = common::populated("snapshot");
    let old = catalog.snapshot();
    IndexWriter::new(catalog.clone()).delete(["a"]).unwrap();
    let new = catalog.snapshot();
    let expr = QueryParser::default().parse("quick").unwrap();
    let old_keys = old
        .search(&expr, &SearchOptions::default())
        .into_iter()
        .map(|h| h.key)
        .collect::<Vec<_>>();
    let new_keys = new
        .search(&expr, &SearchOptions::default())
        .into_iter()
        .map(|h| h.key)
        .collect::<Vec<_>>();
    assert_eq!(old_keys, vec!["a", "b"]);
    assert_eq!(new_keys, vec!["b"]);
}

#[test]
fn reopen_reads_only_published_manifest() {
    let (temp, catalog) = common::populated("reopen");
    let generation = catalog.generation();
    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), generation);
    assert_eq!(reopened.snapshot().live_documents().count(), 4);
}

#[test]
fn failure_after_segment_sync_leaves_orphan_not_visible() {
    let (temp, catalog) = common::populated("fault");
    let before = catalog.generation();
    let result = catalog.add_documents_with_fault(
        vec![common::doc("x", "orphan", "not published")],
        FaultPoint::AfterSegmentSync,
    );
    assert!(result.is_err());
    drop(catalog);
    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), before);
    assert!(
        !reopened
            .snapshot()
            .live_documents()
            .any(|(_, _, d)| d.key == "x")
    );
}

#[test]
fn garbage_collection_waits_for_snapshot_lease() {
    let (_temp, catalog) = common::populated("lease");
    let old = catalog.snapshot();
    let merger = Merger::new(catalog.clone());
    merger.execute(merger.plan_all().unwrap()).unwrap();
    assert!(catalog.collect_garbage().unwrap().is_empty());
    drop(old);
    assert!(!catalog.collect_garbage().unwrap().is_empty());
}

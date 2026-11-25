mod common;
use segmentlex::merge::Merger;
use segmentlex::{IndexWriter, QueryParser, SearchOptions};

#[test]
fn merge_preserves_hits_scores_and_highlights() {
    let (_temp, catalog) = common::populated("merge");
    IndexWriter::new(catalog.clone()).delete(["b"]).unwrap();
    let expr = QueryParser::default()
        .parse("body:\"brown fox\" OR title:segment")
        .unwrap();
    let before = catalog.snapshot().search(&expr, &SearchOptions::default());
    let merger = Merger::new(catalog.clone());
    let receipt = merger.execute(merger.plan_all().unwrap()).unwrap();
    assert_eq!(receipt.live_documents, 3);
    let after = catalog.snapshot().search(&expr, &SearchOptions::default());
    assert_eq!(before, after);
    assert_eq!(catalog.snapshot().segment_count(), 1);
}

#[test]
fn stale_merge_plan_is_rejected() {
    let (_temp, catalog) = common::populated("stale");
    let merger = Merger::new(catalog.clone());
    let plan = merger.plan_all().unwrap();
    IndexWriter::new(catalog.clone()).delete(["a"]).unwrap();
    assert!(merger.execute(plan).is_err());
}

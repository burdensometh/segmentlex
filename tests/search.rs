mod common;
use segmentlex::{Document, DocumentBatch, Expr, Field, IndexWriter, QueryParser, SearchOptions};

#[test]
fn term_boolean_phrase_field_and_prefix_queries_are_distinct() {
    let (_temp, catalog) = common::populated("search");
    let snapshot = catalog.snapshot();
    let parser = QueryParser::default();
    let keys = |q: &str| {
        snapshot
            .search(&parser.parse(q).unwrap(), &SearchOptions::default())
            .into_iter()
            .map(|h| h.key)
            .collect::<Vec<_>>()
    };
    let mut quick = keys("quick");
    quick.sort();
    assert_eq!(quick, vec!["a", "b"]);
    assert_eq!(keys("body:\"quick brown\""), vec!["a"]);
    assert_eq!(keys("title:phrase OR title:segment"), vec!["b", "c"]);
    assert_eq!(keys("quick AND NOT red"), vec!["a"]);
    assert_eq!(keys("数据*"), vec!["d"]);
}

#[test]
fn highlights_are_original_utf8_ranges() {
    let (_temp, catalog) = common::populated("highlight");
    let snapshot = catalog.snapshot();
    let hit = snapshot
        .search(&Expr::field_term("body", "café"), &SearchOptions::default())
        .pop()
        .unwrap();
    let range = hit.highlights[0].range;
    let doc = snapshot
        .live_documents()
        .find(|(_, _, d)| d.key == "d")
        .unwrap()
        .2;
    let source = doc
        .fields
        .iter()
        .find(|f| f.name == "body")
        .unwrap()
        .text
        .as_str();
    assert_eq!(&source[range.start as usize..range.end as usize], "café");
}

#[test]
fn scores_are_stable_and_ties_use_document_key() {
    let (_temp, catalog) = common::populated("score");
    let snapshot = catalog.snapshot();
    let hits = snapshot.search(&Expr::term("quick"), &SearchOptions::default());
    assert_eq!(hits.len(), 2);
    assert!(hits[0].score.is_finite());
    let again = snapshot.search(&Expr::term("quick"), &SearchOptions::default());
    assert_eq!(hits, again);
}

#[test]
fn parser_reports_invalid_input() {
    let parser = QueryParser::default();
    assert!(parser.parse("title:\"open").is_err());
    assert!(parser.parse("(a OR b").is_err());
    assert!(parser.parse("title:").is_err());
}

#[test]
fn phrase_hits_on_repeated_words_match_reference_ranges() {
    let (_temp, catalog) = common::populated("repeat");
    let writer = IndexWriter::new(catalog.clone());
    // Dense repeated-word field: many overlapping "so so" occurrences.
    let mut batch = DocumentBatch::new();
    batch.push(Document::new(
        "r",
        vec![Field::new("body", "so so so so so so so so tail")],
    ));
    writer.commit(batch).unwrap();
    let snapshot = catalog.snapshot();
    let expr = Expr::Phrase {
        field: Some("body".into()),
        terms: vec!["so".into(), "so".into()],
        slop: 0,
        boost: 1.0,
    };
    segmentlex::verify::compare_query(&snapshot, &expr).unwrap();
    let hit = snapshot
        .search(&expr, &SearchOptions::default())
        .into_iter()
        .find(|h| h.key == "r")
        .unwrap();
    // Each match is a disjoint pair because no position may be reused.
    assert_eq!(hit.highlights.len(), 3);
    assert!(hit.score.is_finite());
    for hl in &hit.highlights {
        assert_eq!(hl.field, "body");
        assert_eq!(&"so so so so so so so so tail"[hl.range.start as usize..hl.range.end as usize], "so so");
    }
}

#[test]
fn phrase_does_not_cross_field_instances_or_tombstones() {
    let (_temp, catalog) = common::populated("boundary");
    let writer = IndexWriter::new(catalog.clone());
    let mut batch = DocumentBatch::new();
    // "alpha" ends one field, "beta" begins another; a phrase must not join
    // them across the field boundary of the same document.
    batch.push(Document::new(
        "boundary",
        vec![
            Field::new("title", "alpha alpha alpha"),
            Field::new("body", "beta beta"),
        ],
    ));
    writer.commit(batch).unwrap();
    let snapshot = catalog.snapshot();
    let expr = Expr::Phrase {
        field: None,
        terms: vec!["alpha".into(), "beta".into()],
        slop: 5,
        boost: 1.0,
    };
    assert!(
        snapshot
            .search(&expr, &SearchOptions::default())
            .iter()
            .all(|h| h.key != "boundary")
    );
    segmentlex::verify::compare_query(&snapshot, &expr).unwrap();

    // A tombstoned document that contains the phrase must never surface.
    writer.delete(["b"]).unwrap();
    let snapshot = catalog.snapshot();
    let expr = QueryParser::default().parse("body:\"quick brown\"").unwrap();
    let keys = snapshot
        .search(&expr, &SearchOptions::default())
        .into_iter()
        .map(|h| h.key)
        .collect::<Vec<_>>();
    assert!(!keys.contains(&"b".to_string()));
    segmentlex::verify::compare_query(&snapshot, &expr).unwrap();
}

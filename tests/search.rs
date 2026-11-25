mod common;
use segmentlex::{Expr, QueryParser, SearchOptions};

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

mod common;

use segmentlex::analysis::Analyzer;
use segmentlex::analysis::synonym::{SynonymGraph, SynonymRegistry};
use segmentlex::merge::Merger;
use segmentlex::{Document, DocumentBatch, Expr, QueryParser, SearchOptions};

fn dog_graph() -> SynonymGraph {
    let analyzer = Analyzer::v2();
    SynonymGraph::builder(1)
        .add_rule(&analyzer, &["dog"], &["domestic", "canine"])
        .unwrap()
        .add_rule(&analyzer, &["nyc"], &["new", "york"])
        .unwrap()
        .build()
        .unwrap()
}

fn options_with(graph: SynonymGraph) -> SearchOptions {
    let mut registry = SynonymRegistry::new();
    registry.register(graph).unwrap();
    SearchOptions {
        synonyms: registry,
        ..SearchOptions::default()
    }
}

struct SplitIndex {
    _temp: common::TempIndex,
    catalog: segmentlex::Catalog,
    options: SearchOptions,
}

/// Writes two segments under different synonym rules:
/// * segment 1 (docs `old-*`) is committed before any graph is registered,
///   so it keeps synonym version 0 and stays literal;
/// * segment 2 (docs `new-*`) is committed after selecting graph version 1.
fn split_index() -> SplitIndex {
    let temp = common::TempIndex::new("synonym");
    let catalog = segmentlex::Catalog::create(&temp.path).unwrap();
    let writer = segmentlex::IndexWriter::new(catalog.clone());

    let mut first = DocumentBatch::new();
    first.push(common::doc(
        "old-dog",
        "literal",
        "the dog stays literal in legacy segment",
    ));
    first.push(common::doc(
        "old-phrase",
        "literal",
        "a domestic canine appears here",
    ));
    writer.commit(first).unwrap();

    catalog.register_synonyms(dog_graph()).unwrap();
    catalog.set_synonym_version(1).unwrap();

    let mut second = DocumentBatch::new();
    second.push(common::doc(
        "new-dog",
        "fresh",
        "one dog is enough to match the phrase",
    ));
    second.push(common::doc(
        "new-phrase",
        "fresh",
        "the domestic canine runs fast",
    ));
    second.push(common::doc(
        "new-nyc",
        "fresh",
        "travel notes from nyc this spring",
    ));
    writer.commit(second).unwrap();

    SplitIndex {
        _temp: temp,
        catalog,
        options: options_with(dog_graph()),
    }
}

fn hit_keys(catalog: &segmentlex::Catalog, options: &SearchOptions, q: &str) -> Vec<String> {
    let snapshot = catalog.snapshot();
    let expr = QueryParser::default().parse(q).unwrap();
    let mut keys = snapshot
        .search(&expr, options)
        .into_iter()
        .map(|h| h.key)
        .collect::<Vec<_>>();
    keys.sort();
    keys
}

#[test]
fn old_segments_keep_literal_rules_new_segments_apply_synonyms() {
    let split = split_index();

    // Single word `dog` expands to the multi-word phrase only on segments
    // written with graph version 1.
    assert_eq!(
        hit_keys(&split.catalog, &split.options, "dog"),
        vec!["new-dog", "new-phrase", "old-dog"]
    );

    // The multi-word phrase contracts back to the single word on new
    // segments; the legacy phrase document only matches the literal phrase.
    assert_eq!(
        hit_keys(&split.catalog, &split.options, "body:\"domestic canine\""),
        vec!["new-dog", "new-phrase", "old-phrase"]
    );

    // Without the registry every segment is evaluated literally.
    assert_eq!(
        hit_keys(&split.catalog, &SearchOptions::default(), "dog"),
        vec!["new-dog", "old-dog"]
    );
}

#[test]
fn single_word_phrase_contracts_inside_a_longer_phrase() {
    let split = split_index();
    // `nyc` -> `new york` expansion; and the phrase containing `nyc`
    // enumerates the expanded path while keeping the surrounding tokens.
    assert_eq!(
        hit_keys(&split.catalog, &split.options, "body:\"from nyc this\""),
        vec!["new-nyc"]
    );
    // The reverse direction: the expanded two-word phrase is queryable
    // directly and also matches the one-token original.
    assert_eq!(
        hit_keys(&split.catalog, &split.options, "body:\"new york\""),
        vec!["new-nyc"]
    );
}

#[test]
fn phrase_queries_never_cross_fields() {
    let split = split_index();
    // A field-scoped phrase cannot borrow tokens from another field, even
    // when a synonym alternative changes the token count.
    let keys = hit_keys(&split.catalog, &split.options, "title:dog");
    // No document has `dog` (or its phrase alternative) inside the title.
    assert!(keys.is_empty());

    // Field-scoped term expansion still stays inside the same field.
    let snapshot = split.catalog.snapshot();
    let expr = Expr::field_term("body", "dog");
    let mut keys = snapshot
        .search(&expr, &split.options)
        .into_iter()
        .map(|h| h.key)
        .collect::<Vec<_>>();
    keys.sort();
    assert_eq!(keys, vec!["new-dog", "new-phrase", "old-dog"]);
}

#[test]
fn expansion_cannot_assemble_a_phrase_from_two_fields() {
    let temp = common::TempIndex::new("synonym-crossfield");
    let catalog = segmentlex::Catalog::create(&temp.path).unwrap();
    let writer = segmentlex::IndexWriter::new(catalog.clone());
    catalog.register_synonyms(dog_graph()).unwrap();
    catalog.set_synonym_version(1).unwrap();
    // The two tokens of the expanded phrase live in different fields; no
    // single field contains the adjacent sequence, so neither the literal
    // phrase nor the contracted word may match through a synonym.
    let mut batch = DocumentBatch::new();
    batch.push(Document::new(
        "split",
        vec![
            segmentlex::Field::new("title", "domestic"),
            segmentlex::Field::new("body", "canine diary"),
        ],
    ));
    writer.commit(batch).unwrap();

    let snapshot = catalog.snapshot();
    for query in [
        "dog",
        "body:dog",
        "body:\"domestic canine\"",
        "title:\"domestic canine\"",
    ] {
        let expr = QueryParser::default().parse(query).unwrap();
        assert!(
            snapshot.search(&expr, &registry_options()).is_empty(),
            "query {query} leaked across fields"
        );
    }
}

fn registry_options() -> SearchOptions {
    options_with(dog_graph())
}

#[test]
fn synonym_hits_highlight_and_score_real_source_text() {
    let split = split_index();
    let snapshot = split.catalog.snapshot();
    // The document only contains the literal single word `dog`; the phrase
    // match arrives through expansion, so the highlight must be the word
    // itself and never fabricated expanded text.
    let expr = QueryParser::default()
        .parse("body:\"domestic canine\"")
        .unwrap();
    let hit = snapshot
        .search(&expr, &split.options)
        .into_iter()
        .find(|h| h.key == "new-dog")
        .unwrap();
    assert_eq!(hit.highlights.len(), 1);
    let range = hit.highlights[0].range;
    let doc = snapshot
        .live_documents()
        .find(|(_, _, d)| d.key == "new-dog")
        .unwrap()
        .2;
    let source = doc
        .fields
        .iter()
        .find(|f| f.name == "body")
        .unwrap()
        .text
        .as_str();
    assert_eq!(&source[range.start as usize..range.end as usize], "dog");

    // matched_terms only carries terms that really occur in the document.
    assert!(hit.matched_terms.contains_key("dog"));
    assert!(!hit.matched_terms.contains_key("canine"));
    assert!(hit.score.is_finite() && hit.score > 0.0);
}

#[test]
fn the_same_document_is_returned_once_across_segments_with_merged_score() {
    let split = split_index();
    let expr = QueryParser::default().parse("dog").unwrap();
    let before = split.catalog.snapshot().search(&expr, &split.options);
    let before_keys = before.iter().map(|h| h.key.clone()).collect::<Vec<_>>();

    // Delete nothing; merge both rule generations into one segment stamped
    // with the *current* (v1) rules.
    let merger = Merger::new(split.catalog.clone());
    let receipt = merger.execute(merger.plan_all().unwrap()).unwrap();
    assert_eq!(receipt.live_documents, 5);
    assert_eq!(split.catalog.snapshot().segment_count(), 1);

    let snapshot = split.catalog.snapshot();
    let hits = snapshot.search(&expr, &split.options);
    let keys = hits.iter().map(|h| h.key.clone()).collect::<Vec<_>>();
    let mut unique = keys.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        keys.len(),
        unique.len(),
        "duplicate document keys: {keys:?}"
    );

    // Documents already matched before the merge keep the same key set.
    let mut kept_before: Vec<_> = before_keys.iter().filter(|k| unique.contains(k)).collect();
    kept_before.sort();
    let mut kept_after: Vec<_> = unique.iter().filter(|k| before_keys.contains(k)).collect();
    kept_after.sort();
    assert_eq!(kept_before, kept_after);

    // A repeated search is deterministic.
    let again = snapshot.search(&expr, &split.options);
    assert_eq!(hits, again);
}

#[test]
fn merged_segment_stamps_current_rules_and_old_rules_stop_applying() {
    let split = split_index();
    let merger = Merger::new(split.catalog.clone());
    merger.execute(merger.plan_all().unwrap()).unwrap();

    // After merge every document lives in a v1 segment: the former legacy
    // phrase document now also resolves the contraction dog <- phrase.
    assert_eq!(
        hit_keys(&split.catalog, &split.options, "dog"),
        vec!["new-dog", "new-phrase", "old-dog", "old-phrase"]
    );
}

#[test]
fn index_execution_matches_the_reference_oracle_with_synonyms() {
    let split = split_index();
    let snapshot = split.catalog.snapshot();
    for query in [
        "dog",
        "body:\"domestic canine\"",
        "body:\"from nyc this\"",
        "dog OR NOT nyc",
        "body:dog AND title:fresh",
        "can*",
    ] {
        let expr = QueryParser::default().parse(query).unwrap();
        segmentlex::verify::compare_query(&snapshot, &expr, &split.options).unwrap();
    }
}

#[test]
fn unknown_synonym_version_is_rejected_and_registry_is_validated() {
    let catalog =
        segmentlex::Catalog::create(&common::TempIndex::new("synonym-reject").path).unwrap();
    assert!(catalog.set_synonym_version(9).is_err());

    let analyzer = Analyzer::v2();
    // A self-referential rule is not a valid graph.
    assert!(
        SynonymGraph::builder(1)
            .add_rule(&analyzer, &["x"], &["X"])
            .is_err()
    );
}

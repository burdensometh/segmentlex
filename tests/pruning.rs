//! Block-max pruning tests on a representative deep-tail corpus.
//!
//! The corpus is deliberately skewed: a handful of documents contain a rare,
//! highly discriminative term while thousands of documents share common
//! vocabulary. Full scoring would touch every matching document; the block
//! upper bounds must skip the deep-tail blocks while reproducing the exact
//! results, scores and highlights of exhaustive evaluation.

mod common;

use segmentlex::merge::Merger;
use segmentlex::{
    Catalog, Document, DocumentBatch, Expr, Field, IndexWriter, QueryParser, SearchHit,
    SearchOptions, execute_profiled,
};

const SEGMENTS: usize = 3;
const TAIL_PER_SEGMENT: usize = 100;
const HEAD_PER_SEGMENT: usize = 12;
const BLOCK: usize = 32;

/// Deterministic LCG so the corpus is reproducible without randomness.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
}

fn tail_body(seed: &mut Lcg) -> String {
    // Only common vocabulary; every tail doc matches "common" and "word".
    let fillers = ["common", "word", "plain", "regular", "ordinary"];
    (0..24)
        .map(|_| fillers[(seed.next() as usize) % fillers.len()])
        .collect::<Vec<_>>()
        .join(" ")
}

fn build_catalog(label: &str) -> (common::TempIndex, Catalog) {
    let temp = common::TempIndex::new(label);
    let catalog = Catalog::create(&temp.path).unwrap();
    let writer = IndexWriter::new(catalog.clone());
    for segment in 0..SEGMENTS {
        let mut batch = DocumentBatch::new();
        // Head docs with the rare term first so they cluster into few blocks.
        for head in 0..HEAD_PER_SEGMENT {
            let id = segment * (HEAD_PER_SEGMENT + TAIL_PER_SEGMENT) + head;
            let body = format!(
                "needle marker {} common word common word common word",
                format!("needle{head}")
            );
            batch.push(Document::new(
                format!("head-{id:05}"),
                vec![
                    Field::new("title", format!("Needle report {head}")),
                    Field::new("body", body),
                ],
            ));
        }
        let mut seed = Lcg(0x9e3779b97f4a7c15 ^ ((segment as u64) << 32));
        for tail in 0..TAIL_PER_SEGMENT {
            let id = segment * (HEAD_PER_SEGMENT + TAIL_PER_SEGMENT) + HEAD_PER_SEGMENT + tail;
            batch.push(Document::new(
                format!("tail-{id:05}"),
                vec![
                    Field::new("title", "Regular note"),
                    Field::new("body", tail_body(&mut seed)),
                ],
            ));
        }
        writer.commit(batch).unwrap();
    }
    (temp, catalog)
}

fn exhaustive(snapshot: &segmentlex::Snapshot, expr: &Expr, limit: usize) -> Vec<SearchHit> {
    // limit = usize::MAX removes pruning pressure and forces every block to
    // survive, exercising the same exact scoring path without skipping work.
    let options = SearchOptions {
        limit,
        offset: 0,
        ..SearchOptions::default()
    };
    snapshot.search(expr, &options)
}

fn default_search(snapshot: &segmentlex::Snapshot, expr: &Expr) -> Vec<SearchHit> {
    snapshot.search(expr, &SearchOptions::default())
}

#[test]
fn term_query_prunes_deep_tail_but_keeps_exact_results() {
    let (_temp, catalog) = build_catalog("prune-term");
    let snapshot = catalog.snapshot();
    let expr = Expr::term("needle");

    let (hits, profile) = execute_profiled(&snapshot, &expr, &SearchOptions::default());
    let expected = exhaustive(&snapshot, &expr, 10);

    assert_eq!(hits, expected);
    assert_eq!(hits.len(), 10);
    // Head docs (36, the only needle matches) cluster into one block per
    // segment; every deep-tail block is masked out by the bound tree before
    // any scoring happens. The fully-scored set stays a small fraction
    // (roughly a tenth) of the live corpus regardless of corpus size.
    let total_live = snapshot.live_documents().count();
    assert!(
        profile.fully_scored * 8 <= total_live,
        "expected deep-tail pruning, got {profile:?} of {total_live} docs"
    );
    let skipped = profile.blocks_unreachable + profile.blocks_pruned;
    assert!(
        skipped >= profile.blocks_scored * 2,
        "weak pruning: {profile:?}"
    );
    // The rare-term matches all outrank the deep tail and win the top-K.
    assert!(hits.iter().all(|hit| hit.key.starts_with("head-")));
    // Every retained hit keeps its highlights and matched terms.
    assert!(hits.iter().all(|hit| !hit.highlights.is_empty()));
    assert!(
        hits.iter()
            .all(|hit| hit.matched_terms.contains_key("needle"))
    );

    // Requesting every match disables pruning pressure: nothing is dropped.
    let all_hits = exhaustive(&snapshot, &expr, usize::MAX);
    assert_eq!(all_hits.len(), SEGMENTS * HEAD_PER_SEGMENT);
    assert!(all_hits.iter().all(|hit| hit.key.starts_with("head-")));
}

#[test]
fn boolean_and_phrase_queries_match_exhaustive_oracle() {
    let (_temp, catalog) = build_catalog("prune-bool");
    let snapshot = catalog.snapshot();
    let parser = QueryParser::default();
    // Exactness is mandatory for every shape. Wide queries that match the
    // whole corpus legitimately keep loose bounds (their supremum is high),
    // so pruning effectiveness is asserted separately on selective queries.
    let queries = [
        "needle",
        "needle AND common",
        "title:needle",
        "body:\"needle marker\" OR title:report",
        "common AND NOT needle",
        "nee*",
        "(needle OR marker) AND common",
        "needle OR ordinary",
        "body:\"common word\"",
        "NOT needle",
    ];
    for query in queries {
        let expr = parser.parse(query).unwrap();
        let (hits, profile) = execute_profiled(&snapshot, &expr, &SearchOptions::default());
        // Full result set through the no-pressure exhaustive path.
        let expected = exhaustive(&snapshot, &expr, usize::MAX);
        let expected_top: Vec<SearchHit> = expected.iter().take(10).cloned().collect();
        assert_eq!(hits, expected_top, "results diverged for query {query}");
        // Pruning must never silently drop matched documents.
        assert!(
            profile.fully_scored >= hits.len(),
            "scored fewer docs than returned for {query}"
        );
        // The zero-score subtree (NOT) and wide OR still enumerate exactly.
        let wide = default_search(&snapshot, &expr);
        assert_eq!(wide, expected_top, "default path diverged for {query}");
    }

    // Discriminative queries must prune the deep tail aggressively.
    let needle = parser.parse("needle AND common").unwrap();
    let (_, profile) = execute_profiled(&snapshot, &needle, &SearchOptions::default());
    let total_live = snapshot.live_documents().count();
    assert!(
        profile.fully_scored * 4 <= total_live,
        "intersection should prune aggressively: {profile:?}"
    );
    assert!(profile.blocks_unreachable + profile.blocks_pruned > 0);
}

#[test]
fn offsets_and_pagination_remain_stable_under_pruning() {
    let (_temp, catalog) = build_catalog("prune-page");
    let snapshot = catalog.snapshot();
    let expr = Expr::term("needle");
    let first = SearchOptions {
        limit: 10,
        offset: 0,
        ..SearchOptions::default()
    };
    let second = SearchOptions {
        limit: 10,
        offset: 10,
        ..SearchOptions::default()
    };
    let page_one = snapshot.search(&expr, &first);
    let page_two = snapshot.search(&expr, &second);
    let full = exhaustive(&snapshot, &expr, usize::MAX);
    assert_eq!(page_one, full[..10]);
    assert_eq!(page_two, full[10..20]);
    assert_ne!(page_one, page_two);
    // Highlights point at the original term text.
    for hit in page_one.iter().chain(page_two.iter()) {
        for highlight in &hit.highlights {
            let doc = snapshot
                .live_documents()
                .find(|(_, _, d)| d.key == hit.key)
                .unwrap()
                .2;
            let source = doc
                .fields
                .iter()
                .find(|f| f.name == highlight.field)
                .unwrap()
                .text
                .as_str();
            let range = highlight.range;
            let sliced = &source[range.start as usize..range.end as usize];
            // The stored text is the context window centered on the range;
            // the range itself must always cut the original field text.
            assert!(highlight.text.contains(sliced));
            assert!(source.is_char_boundary(range.start as usize));
            assert!(source.is_char_boundary(range.end as usize));
        }
    }
}

#[test]
fn deletions_do_not_invalidate_block_bounds() {
    let (_temp, catalog) = build_catalog("prune-delete");
    let writer = IndexWriter::new(catalog.clone());
    // Delete half of the head documents and a random-looking slice of tails.
    let to_delete: Vec<String> = (0..SEGMENTS)
        .flat_map(|segment| {
            let base = segment * (HEAD_PER_SEGMENT + TAIL_PER_SEGMENT);
            (0..HEAD_PER_SEGMENT / 2).map(move |head| format!("head-{:05}", base + head))
        })
        .chain((0..14).map(|i| format!("tail-{:05}", HEAD_PER_SEGMENT + i * 6)))
        .collect();
    writer.delete(to_delete).unwrap();

    let snapshot = catalog.snapshot();
    let parser = QueryParser::default();
    for query in [
        "needle",
        "needle AND common",
        "common AND NOT needle",
        "body:\"needle marker\"",
    ] {
        let expr = parser.parse(query).unwrap();
        let (hits, _) = execute_profiled(&snapshot, &expr, &SearchOptions::default());
        let expected = exhaustive(&snapshot, &expr, usize::MAX)
            .into_iter()
            .take(10)
            .collect::<Vec<_>>();
        assert_eq!(hits, expected, "post-delete divergence for {query}");
        assert!(hits.iter().all(|hit| snapshot.is_live(&hit.key)));
    }
    // Wide queries stay exact even when their bounds are too loose to prune.
    for query in ["needle OR ordinary", "body:\"common word\""] {
        let expr = parser.parse(query).unwrap();
        let hits = default_search(&snapshot, &expr);
        let expected = exhaustive(&snapshot, &expr, usize::MAX)
            .into_iter()
            .take(10)
            .collect::<Vec<_>>();
        assert_eq!(hits, expected, "wide-query divergence for {query}");
    }
}

#[test]
fn merged_segments_keep_bounds_and_exact_hits() {
    let (_temp, catalog) = build_catalog("prune-merge");
    // The rare-term query actually exercises pruning; the wide OR would keep
    // every block alive because its upper bounds cover the whole deep tail.
    let expr = QueryParser::default().parse("needle").unwrap();
    let before = {
        let snapshot = catalog.snapshot();
        let (hits, profile) = execute_profiled(&snapshot, &expr, &SearchOptions::default());
        assert!(profile.blocks_unreachable > 0);
        assert_eq!(hits, exhaustive(&snapshot, &expr, 10));
        hits
    };

    let merger = Merger::new(catalog.clone());
    merger.execute(merger.plan_all().unwrap()).unwrap();
    assert_eq!(catalog.snapshot().segment_count(), 1);

    let snapshot = catalog.snapshot();
    let (after, profile) = execute_profiled(&snapshot, &expr, &SearchOptions::default());
    assert_eq!(before, after);
    assert!(
        profile.blocks_unreachable > 0,
        "merged segment should still prune: {profile:?}"
    );
    assert_eq!(after, exhaustive(&snapshot, &expr, 10));

    // Wide boolean queries over the merged segment stay exact as well, even
    // though their summed supremum keeps every populated block alive.
    let wide = QueryParser::default().parse("needle OR common").unwrap();
    let wide_hits = default_search(&snapshot, &wide);
    let wide_expected = exhaustive(&snapshot, &wide, usize::MAX)
        .into_iter()
        .take(10)
        .collect::<Vec<_>>();
    assert_eq!(wide_hits, wide_expected);
}

#[test]
fn block_size_constant_aligns_with_segment_blocks() {
    // Guard against accidental changes that would desynchronize the ordinal
    // blocks used by the bound tree and the scoped evaluator.
    assert_eq!(segmentlex::postings::BLOCK_SIZE as usize, BLOCK);
}

#[test]
fn block_upper_bounds_dominate_exact_scores_end_to_end() {
    let (_temp, catalog) = build_catalog("prune-bound");
    // Delete some documents so the bound must hold against a live view that
    // differs from the raw segment contents. IDs follow the segment stride.
    let stride = HEAD_PER_SEGMENT + TAIL_PER_SEGMENT;
    let to_delete = [
        "head-00000".to_string(),
        format!("head-{:05}", stride + 3),
        format!("tail-{:05}", 2 * stride + HEAD_PER_SEGMENT + 7),
    ];
    IndexWriter::new(catalog.clone()).delete(to_delete).unwrap();

    let snapshot = catalog.snapshot();
    let stats = segmentlex::CorpusStats::from_snapshot(&snapshot);
    let analyzer = segmentlex::analysis::Analyzer::v2();
    let bm25 = SearchOptions::default().bm25;
    let parser = QueryParser::default();
    let queries = [
        "needle",
        "needle AND common",
        "needle OR word",
        "common AND NOT needle",
        "body:\"common word\"",
        "nee*",
        "NOT needle",
    ];

    for raw in queries {
        let expr = parser.parse(raw).unwrap();
        // Exact hits across the whole snapshot, computed once per query with
        // pruning pressure removed so every match is retained.
        let exact = snapshot.search(
            &expr,
            &SearchOptions {
                limit: usize::MAX,
                ..SearchOptions::default()
            },
        );
        let exact_by_key: std::collections::BTreeMap<_, _> =
            exact.iter().map(|hit| (hit.key.clone(), hit)).collect();

        for segment in snapshot.segments() {
            let tree = segmentlex::query::BoundTree::build(
                &snapshot, segment, &expr, &stats, &bm25, &analyzer,
            );
            let summaries = tree.summaries();
            let block_size = segmentlex::postings::BLOCK_SIZE;
            for (block, summary) in summaries.iter().enumerate() {
                let start = block as u32 * block_size;
                let end = (start + block_size).min(segment.docs.len() as u32);
                let mut any_match = false;
                for ordinal in start..end {
                    let Some(doc) = segment.document(ordinal) else {
                        continue;
                    };
                    if !snapshot.is_live(&doc.key) {
                        continue;
                    }
                    let Some(hit) = exact_by_key.get(&doc.key) else {
                        continue;
                    };
                    any_match = true;
                    assert!(
                        summary.upper >= hit.score,
                        "bound {} below exact {} for {} in block {} ({})",
                        summary.upper,
                        hit.score,
                        doc.key,
                        block,
                        raw
                    );
                    assert!(
                        summary
                            .min_key
                            .as_deref()
                            .is_some_and(|key| key <= doc.key.as_str()),
                        "block min_key must not exceed any live key ({raw})"
                    );
                }
                assert_eq!(
                    summary.present, any_match,
                    "presence mask wrong for block {block} ({raw})"
                );
                if !any_match {
                    assert!(summary.min_key.is_none());
                }
            }
        }
    }
}

#[test]
fn pruning_matches_exhaustive_across_options_and_shapes() {
    let (_temp, catalog) = build_catalog("prune-adversarial");
    let snapshot = catalog.snapshot();
    let parser = QueryParser::default();
    let queries = [
        "needle",
        "common",
        "needle AND common",
        "needle OR common",
        "needle OR ordinary",
        "common AND NOT needle",
        "NOT needle",
        "title:needle",
        "nee*",
        "body:\"common word\"",
        "body:\"needle marker\"",
        "(needle OR marker) AND (common OR word)",
    ];
    // Vary BM25 parameters, limits and offsets, including a limit smaller
    // than one block so threshold pruning engages almost immediately.
    let bm25_variants = [
        segmentlex::Bm25 { k1: 1.2, b: 0.75 },
        segmentlex::Bm25 { k1: 2.0, b: 1.0 },
    ];
    let windows = [(1usize, 0usize), (3, 0), (10, 0), (10, 7), (5, 30)];

    for raw in queries {
        let expr = parser.parse(raw).unwrap();
        for bm25 in bm25_variants {
            for (limit, offset) in windows {
                let pruned_options = SearchOptions {
                    limit,
                    offset,
                    bm25,
                    ..SearchOptions::default()
                };
                let pruned = snapshot.search(&expr, &pruned_options);

                let exhaustive_options = SearchOptions {
                    limit: usize::MAX,
                    offset: 0,
                    bm25,
                    ..SearchOptions::default()
                };
                let expected = snapshot
                    .search(&expr, &exhaustive_options)
                    .into_iter()
                    .skip(offset)
                    .take(limit)
                    .collect::<Vec<SearchHit>>();

                assert_eq!(
                    pruned, expected,
                    "divergence for {raw} bm25={bm25:?} limit={limit} offset={offset}"
                );
            }
        }
    }
}

mod common;

use std::fs;
use std::path::Path;

use segmentlex::merge::Merger;
use segmentlex::recover::{self, CurrentState, Publication, RecoveryDecision};
use segmentlex::verify;
use segmentlex::{
    Catalog, CatalogError, DocumentBatch, FaultPoint, IndexWriter, QueryParser, SearchOptions,
};

fn dir_listing(root: &Path) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                out.push((rel, entry.metadata().unwrap().len()));
            }
        }
    }
    out.sort();
    out
}

/// Two committed generations: {a, b} then {c, d}.
fn build_two_generations(label: &str) -> (common::TempIndex, Catalog) {
    let temp = common::TempIndex::new(label);
    let catalog = Catalog::create(&temp.path).unwrap();
    let writer = IndexWriter::new(catalog.clone());
    let mut first = DocumentBatch::new();
    first.push(common::doc("a", "Rust search", "quick brown fox builds an index"));
    first.push(common::doc("b", "Phrase query", "quick red fox checks exact positions"));
    writer.commit(first).unwrap();
    let mut second = DocumentBatch::new();
    second.push(common::doc("c", "Segment merge", "brown fox remains stable after merge"));
    second.push(common::doc("d", "Unicode café", "数据库 café search"));
    writer.commit(second).unwrap();
    (temp, catalog)
}

fn unpublished_draft(writer: &IndexWriter) {
    let mut draft = DocumentBatch::new();
    draft.push(common::doc("e", "Draft", "an unpublished draft generation"));
    let err = writer
        .commit_with_fault(draft, FaultPoint::AfterManifestWrite)
        .unwrap_err();
    assert!(matches!(
        err,
        CatalogError::Injected(FaultPoint::AfterManifestWrite)
    ));
}

#[test]
fn lost_current_recovers_last_published_and_preserves_results() {
    let (temp, catalog) = build_two_generations("recover-lost");
    let writer = IndexWriter::new(catalog.clone());
    writer.delete(["a"]).unwrap();
    assert_eq!(catalog.generation(), 3);

    let queries = ["quick", "body:\"brown fox\"", "title:merge OR café", "qu*", "fox"];
    let exprs: Vec<_> = queries
        .iter()
        .map(|q| QueryParser::default().parse(q).unwrap())
        .collect();
    let options = SearchOptions {
        limit: usize::MAX,
        ..SearchOptions::default()
    };
    let expected: Vec<_> = exprs
        .iter()
        .map(|e| catalog.snapshot().search(e, &options))
        .collect();

    // Crash after the manifest write: generation 4 is on disk, complete
    // looking, but the pointer swap never happened so it was never published.
    unpublished_draft(&writer);
    assert_eq!(catalog.generation(), 3);
    drop(catalog);

    fs::remove_file(temp.path.join("CURRENT")).unwrap();
    let before = dir_listing(&temp.path);

    let report = recover::inspect(&temp.path).unwrap();
    assert_eq!(report.current, CurrentState::Missing);
    assert_eq!(report.decision, RecoveryDecision::Propose(3));
    let tip = report
        .assessments
        .iter()
        .find(|a| a.name_generation == 4)
        .unwrap();
    assert_eq!(tip.publication, Publication::Unproven);
    assert!(tip.problems.is_empty(), "the unpublished tip looks complete");
    assert!(!tip.eligible);
    for generation in 0..=3 {
        let assessment = report
            .assessments
            .iter()
            .find(|a| a.name_generation == generation)
            .unwrap();
        assert!(assessment.eligible, "generation {generation} must be eligible");
    }
    assert!(
        report
            .evidence
            .iter()
            .any(|line| line.contains("never published"))
    );
    // Inspection is strictly read-only.
    assert_eq!(before, dir_listing(&temp.path));

    // Confirmation must name exactly the proposed candidate.
    assert!(recover::apply(&temp.path, 2).is_err());
    assert!(recover::apply(&temp.path, 4).is_err());
    assert_eq!(before, dir_listing(&temp.path));

    let outcome = recover::apply(&temp.path, 3).unwrap();
    assert_eq!(outcome.restored, 3);
    assert!(outcome.verification.is_valid());

    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), 3);
    let snapshot = reopened.snapshot();
    for (expr, want) in exprs.iter().zip(&expected) {
        let got = snapshot.search(expr, &options);
        assert_eq!(&got, want, "results diverged for {expr:?}");
        verify::compare_query(&snapshot, expr).unwrap();
    }
    assert!(!snapshot.is_live("a"));
    assert!(!snapshot.live_documents().any(|(_, _, d)| d.key == "e"));
    assert_eq!(snapshot.live_documents().count(), 3);
}

#[test]
fn corrupted_current_recovers_ignoring_unpublished_tip() {
    let (temp, catalog) = build_two_generations("recover-corrupt");
    let writer = IndexWriter::new(catalog.clone());
    unpublished_draft(&writer);
    drop(catalog);
    fs::write(temp.path.join("CURRENT"), b"\xff\xfe not a pointer").unwrap();

    let report = recover::inspect(&temp.path).unwrap();
    assert!(matches!(report.current, CurrentState::InvalidPointer { .. }));
    assert_eq!(report.decision, RecoveryDecision::Propose(2));

    recover::apply(&temp.path, 2).unwrap();
    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), 2);
    assert_eq!(
        fs::read_to_string(temp.path.join("CURRENT")).unwrap(),
        "manifest-00000000000000000002.txt"
    );
    assert!(!reopened.snapshot().live_documents().any(|(_, _, d)| d.key == "e"));
}

#[test]
fn dangling_current_falls_back_to_chain_evidence() {
    let (temp, catalog) = build_two_generations("recover-dangling");
    let generation = catalog.generation();
    drop(catalog);
    fs::write(
        temp.path.join("CURRENT"),
        "manifest-00000000000000000009.txt",
    )
    .unwrap();

    let report = recover::inspect(&temp.path).unwrap();
    assert!(matches!(report.current, CurrentState::Dangling { .. }));
    assert_eq!(report.decision, RecoveryDecision::Propose(generation));

    recover::apply(&temp.path, generation).unwrap();
    assert_eq!(Catalog::open(&temp.path).unwrap().generation(), generation);
}

#[test]
fn complete_but_unpublished_version_is_never_enabled() {
    let temp = common::TempIndex::new("recover-unpublished");
    let catalog = Catalog::create(&temp.path).unwrap();
    let writer = IndexWriter::new(catalog.clone());
    let mut batch = DocumentBatch::new();
    batch.push(common::doc("x", "Only draft", "never published"));
    writer
        .commit_with_fault(batch, FaultPoint::AfterManifestWrite)
        .unwrap_err();
    drop(catalog);
    fs::remove_file(temp.path.join("CURRENT")).unwrap();

    let report = recover::inspect(&temp.path).unwrap();
    let tip = report
        .assessments
        .iter()
        .find(|a| a.name_generation == 1)
        .unwrap();
    assert!(tip.problems.is_empty(), "the draft manifest verifies");
    assert_eq!(tip.publication, Publication::Unproven);
    assert!(!tip.eligible);
    assert_eq!(report.decision, RecoveryDecision::Propose(0));

    recover::apply(&temp.path, 0).unwrap();
    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), 0);
    assert_eq!(reopened.snapshot().live_documents().count(), 0);
}

#[test]
fn no_proven_candidate_keeps_status_quo() {
    let temp = common::TempIndex::new("recover-none");
    let catalog = Catalog::create(&temp.path).unwrap();
    let writer = IndexWriter::new(catalog.clone());
    let mut batch = DocumentBatch::new();
    batch.push(common::doc("x", "Solo", "the only generation"));
    writer.commit(batch).unwrap();
    drop(catalog);
    // Lose CURRENT and every earlier manifest: generation 1 stands alone.
    fs::remove_file(temp.path.join("CURRENT")).unwrap();
    fs::remove_file(temp.path.join("manifests/manifest-00000000000000000000.txt")).unwrap();

    let report = recover::inspect(&temp.path).unwrap();
    assert_eq!(report.decision, RecoveryDecision::Unresolved);
    assert!(report.assessments.iter().all(|a| !a.eligible));
    assert!(
        report
            .evidence
            .iter()
            .any(|line| line.contains("never published"))
    );

    assert!(recover::apply(&temp.path, 1).is_err());
    assert!(!temp.path.join("CURRENT").exists());
    assert!(Catalog::open(&temp.path).is_err());
}

#[test]
fn contested_generation_is_not_enabled() {
    let (temp, catalog) = build_two_generations("recover-conflict");
    drop(catalog);
    fs::remove_file(temp.path.join("CURRENT")).unwrap();
    // A stray copy claims generation 1 under a different file name.
    fs::copy(
        temp.path.join("manifests/manifest-00000000000000000001.txt"),
        temp.path.join("manifests/manifest-00000000000000000009.txt"),
    )
    .unwrap();

    let report = recover::inspect(&temp.path).unwrap();
    assert!(
        report
            .evidence
            .iter()
            .any(|line| line.contains("generation 1 is claimed"))
    );
    for name_generation in [1, 9] {
        let assessment = report
            .assessments
            .iter()
            .find(|a| a.name_generation == name_generation)
            .unwrap();
        assert!(!assessment.eligible, "generation file {name_generation} is contested");
    }
    // Generation 2 is the unproven tip; generation 0 is the unique candidate.
    assert_eq!(report.decision, RecoveryDecision::Propose(0));
    recover::apply(&temp.path, 0).unwrap();
    assert_eq!(Catalog::open(&temp.path).unwrap().generation(), 0);
}

#[test]
fn interrupted_pointer_swap_is_evidence_not_publication() {
    let (temp, catalog) = build_two_generations("recover-tmp");
    drop(catalog);
    fs::remove_file(temp.path.join("CURRENT")).unwrap();
    fs::write(
        temp.path.join("CURRENT.tmp"),
        "manifest-00000000000000000002.txt",
    )
    .unwrap();

    let report = recover::inspect(&temp.path).unwrap();
    assert!(
        report
            .evidence
            .iter()
            .any(|line| line.contains("interrupted"))
    );
    // The interrupted swap does not prove generation 2 was published.
    assert_eq!(report.decision, RecoveryDecision::Propose(1));

    recover::apply(&temp.path, 1).unwrap();
    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), 1);
    assert!(!reopened.snapshot().live_documents().any(|(_, _, d)| d.key == "c"));
}

#[test]
fn publish_during_confirmation_is_not_overwritten() {
    let (temp, catalog) = build_two_generations("recover-race");
    let writer = IndexWriter::new(catalog.clone());
    fs::remove_file(temp.path.join("CURRENT")).unwrap();
    let report = recover::inspect(&temp.path).unwrap();
    // Generation 2 is the unproven tip once CURRENT is gone.
    assert_eq!(report.decision, RecoveryDecision::Propose(1));

    // Another process with the catalog still open publishes a new generation
    // while the recovery confirmation is pending.
    let mut more = DocumentBatch::new();
    more.push(common::doc("e", "Late arrival", "published while recovery waited"));
    writer.commit(more).unwrap();
    assert_eq!(catalog.generation(), 3);

    let err = recover::apply(&temp.path, 1).unwrap_err();
    assert!(matches!(err, CatalogError::Conflict(_)));

    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), 3);
    assert!(
        reopened
            .snapshot()
            .live_documents()
            .any(|(_, _, d)| d.key == "e")
    );
}

#[test]
fn healthy_index_needs_no_recovery() {
    let (temp, catalog) = build_two_generations("recover-healthy");
    let generation = catalog.generation();
    drop(catalog);

    let report = recover::inspect(&temp.path).unwrap();
    assert!(matches!(report.current, CurrentState::Valid { .. }));
    assert_eq!(report.decision, RecoveryDecision::NotNeeded);
    assert!(recover::apply(&temp.path, generation).is_err());
    assert_eq!(Catalog::open(&temp.path).unwrap().generation(), generation);
}

#[test]
fn recovered_view_after_merge_and_delete_matches_selected_version() {
    let (temp, catalog) = build_two_generations("recover-merge");
    let writer = IndexWriter::new(catalog.clone());
    writer.delete(["a"]).unwrap();
    let merger = Merger::new(catalog.clone());
    merger.execute(merger.plan_all().unwrap()).unwrap();
    assert_eq!(catalog.generation(), 4);

    // The merged manifest still carries the deletion view for a key that no
    // segment contains anymore; capture the exact view of generation 4.
    let snapshot4 = catalog.snapshot();
    let expr = QueryParser::default().parse("fox").unwrap();
    let options = SearchOptions::default();
    let expected = snapshot4.search(&expr, &options);
    let expected_live: Vec<_> = snapshot4
        .live_documents()
        .map(|(_, _, d)| d.key.clone())
        .collect();

    // One more generation publishes, then CURRENT is lost: generation 5
    // becomes the unproven tip and generation 4 the recovery candidate.
    let mut more = DocumentBatch::new();
    more.push(common::doc("f", "Tail", "published after the merge"));
    writer.commit(more).unwrap();
    drop(snapshot4);
    drop(catalog);
    fs::remove_file(temp.path.join("CURRENT")).unwrap();

    let report = recover::inspect(&temp.path).unwrap();
    assert_eq!(report.decision, RecoveryDecision::Propose(4));
    recover::apply(&temp.path, 4).unwrap();

    let reopened = Catalog::open(&temp.path).unwrap();
    assert_eq!(reopened.generation(), 4);
    let snapshot = reopened.snapshot();
    assert_eq!(snapshot.search(&expr, &options), expected);
    let live: Vec<_> = snapshot
        .live_documents()
        .map(|(_, _, d)| d.key.clone())
        .collect();
    assert_eq!(live, expected_live);
    assert!(!snapshot.is_live("a"));
}

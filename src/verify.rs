//! Structural and semantic verification that does not trust query execution.

use std::collections::BTreeSet;
use std::fmt;

use crate::catalog::{Manifest, Snapshot};
use crate::postings::Segment;
use crate::query::{Expr, SearchOptions, reference};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationIssue {
    pub segment: Option<u64>,
    pub document: Option<String>,
    pub message: String,
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VerificationReport {
    pub segments: usize,
    pub documents: usize,
    pub terms: usize,
    pub postings: usize,
    pub issues: Vec<VerificationIssue>,
}
impl VerificationReport {
    pub fn is_valid(&self) -> bool {
        self.issues.is_empty()
    }
}
impl fmt::Display for VerificationReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "segments={} documents={} terms={} postings={} issues={}",
            self.segments,
            self.documents,
            self.terms,
            self.postings,
            self.issues.len()
        )
    }
}

pub fn verify_snapshot(snapshot: &Snapshot) -> VerificationReport {
    let segments: Vec<&Segment> = snapshot.segments().collect();
    verify_view(snapshot.manifest(), &segments)
}

/// Verifies a manifest's segment set and deletion view without going through
/// a live catalog, so recovery can audit versions that are not currently
/// published. Checks segment structure and that applying the deletion view
/// leaves at most one live copy of every document key.
pub fn verify_view(manifest: &Manifest, segments: &[&Segment]) -> VerificationReport {
    let mut report = VerificationReport::default();
    let mut live_keys = BTreeSet::new();
    for segment in segments {
        report.segments += 1;
        verify_segment(segment, &mut report);
        for doc in &segment.docs {
            if !manifest.deleted.contains(&doc.key) && !live_keys.insert(doc.key.clone()) {
                report.issues.push(VerificationIssue {
                    segment: Some(segment.id),
                    document: Some(doc.key.clone()),
                    message: "live document key appears in multiple active segments".into(),
                })
            }
        }
    }
    report
}

pub fn compare_query(snapshot: &Snapshot, expr: &Expr) -> Result<(), String> {
    let indexed = snapshot
        .search(
            expr,
            &SearchOptions {
                limit: usize::MAX,
                ..SearchOptions::default()
            },
        )
        .into_iter()
        .map(|h| h.key)
        .collect::<BTreeSet<_>>();
    let expected = reference::matching_keys(snapshot, expr);
    if indexed == expected {
        Ok(())
    } else {
        Err(format!(
            "query mismatch: indexed={indexed:?} reference={expected:?}"
        ))
    }
}

fn verify_segment(segment: &Segment, report: &mut VerificationReport) {
    report.documents += segment.docs.len();
    report.terms += segment.postings.len();
    let mut seen_keys = BTreeSet::new();
    for doc in &segment.docs {
        if !seen_keys.insert(doc.key.clone()) {
            report.issues.push(VerificationIssue {
                segment: Some(segment.id),
                document: Some(doc.key.clone()),
                message: "duplicate document key inside segment".into(),
            })
        }
        let names = doc
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<BTreeSet<_>>();
        if names.len() != doc.fields.len() {
            report.issues.push(VerificationIssue {
                segment: Some(segment.id),
                document: Some(doc.key.clone()),
                message: "duplicate stored field name".into(),
            })
        }
    }
    for (key, list) in &segment.postings {
        report.postings += list.len();
        let mut last = None;
        for posting in list {
            if last.is_some_and(|value| posting.doc <= value) {
                report.issues.push(issue(
                    segment,
                    "posting ordinals are not strictly increasing",
                ))
            }
            last = Some(posting.doc);
            let Some(doc) = segment.document(posting.doc) else {
                report
                    .issues
                    .push(issue(segment, "posting refers to missing document"));
                continue;
            };
            let Some(field) = doc.fields.iter().find(|f| f.name == key.field) else {
                report
                    .issues
                    .push(issue(segment, "posting refers to missing field"));
                continue;
            };
            if posting.positions.len() != posting.offsets.len() {
                report
                    .issues
                    .push(issue(segment, "position and offset counts differ"));
                continue;
            }
            let mut previous = None;
            for (position, range) in posting.positions.iter().zip(&posting.offsets) {
                if previous.is_some_and(|value| *position <= value) {
                    report
                        .issues
                        .push(issue(segment, "positions are not strictly increasing"))
                }
                previous = Some(*position);
                let start = range.start as usize;
                let end = range.end as usize;
                if start > end
                    || end > field.text.len()
                    || !field.text.is_char_boundary(start)
                    || !field.text.is_char_boundary(end)
                {
                    report.issues.push(VerificationIssue {
                        segment: Some(segment.id),
                        document: Some(doc.key.clone()),
                        message: "posting offset is not a valid source UTF-8 range".into(),
                    })
                }
            }
        }
    }
}
fn issue(segment: &Segment, message: &str) -> VerificationIssue {
    VerificationIssue {
        segment: Some(segment.id),
        document: None,
        message: message.into(),
    }
}

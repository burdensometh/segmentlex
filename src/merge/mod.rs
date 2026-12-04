use std::collections::BTreeSet;

use crate::analysis::Analyzer;
use crate::catalog::{Catalog, CatalogError, FaultPoint};
use crate::model::{Document, Field, Generation};
use crate::postings::{Segment, SegmentId};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergePlan {
    pub base_generation: Generation,
    pub inputs: BTreeSet<SegmentId>,
    pub expected_live_documents: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergeReceipt {
    pub old_generation: Generation,
    pub new_generation: Generation,
    pub retired_segments: BTreeSet<SegmentId>,
    pub output_segment: SegmentId,
    pub live_documents: usize,
}

pub struct Merger {
    catalog: Catalog,
}

impl Merger {
    pub fn new(catalog: Catalog) -> Self {
        Self { catalog }
    }

    pub fn plan_all(&self) -> Option<MergePlan> {
        let snapshot = self.catalog.snapshot();
        let inputs: BTreeSet<_> = snapshot.manifest().segments.iter().map(|m| m.id).collect();
        if inputs.len() < 2 {
            return None;
        }
        Some(MergePlan {
            base_generation: snapshot.generation(),
            inputs,
            expected_live_documents: snapshot.live_documents().count(),
        })
    }

    pub fn execute(&self, plan: MergePlan) -> Result<MergeReceipt, CatalogError> {
        self.execute_with_fault(plan, FaultPoint::None)
    }

    pub fn execute_with_fault(
        &self,
        plan: MergePlan,
        fault: FaultPoint,
    ) -> Result<MergeReceipt, CatalogError> {
        let snapshot = self.catalog.snapshot();
        if snapshot.generation() != plan.base_generation {
            return Err(CatalogError::Conflict(
                "merge plan generation is stale".into(),
            ));
        }
        let actual: BTreeSet<_> = snapshot.manifest().segments.iter().map(|m| m.id).collect();
        if !plan.inputs.is_subset(&actual) {
            return Err(CatalogError::Conflict(
                "merge input segment is no longer active".into(),
            ));
        }
        let mut docs = Vec::new();
        for segment in snapshot.segments().filter(|s| plan.inputs.contains(&s.id)) {
            for doc in &segment.docs {
                if snapshot.is_live(&doc.key) {
                    docs.push(Document::new(
                        doc.key.clone(),
                        doc.fields
                            .iter()
                            .map(|f| Field::new(f.name.clone(), f.text.clone()))
                            .collect(),
                    ));
                }
            }
        }
        docs.sort_by(|a, b| a.key.cmp(&b.key));
        if docs.len() != plan.expected_live_documents {
            return Err(CatalogError::Conflict(
                "live document set changed while planning merge".into(),
            ));
        }
        let output_id = snapshot.manifest().next_segment_id;
        let synonym_version = self.catalog.current_synonym_version();
        let new_segment =
            Segment::build_with_synonyms(output_id, docs, &Analyzer::v2(), synonym_version)
                .map_err(CatalogError::Invalid)?;
        drop(snapshot);
        let new_generation =
            self.catalog
                .publish_merged(plan.base_generation, new_segment, &plan.inputs, fault)?;
        Ok(MergeReceipt {
            old_generation: plan.base_generation,
            new_generation,
            retired_segments: plan.inputs,
            output_segment: output_id,
            live_documents: plan.expected_live_documents,
        })
    }
}

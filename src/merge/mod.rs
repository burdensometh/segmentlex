//! Size-, deletion-ratio- and level-aware compaction.
//!
//! A merge never mutates its inputs and never publishes a partial output. Planning
//! reads one immutable snapshot; execution rewrites the live documents of the
//! selected inputs into a single new segment, stages that file outside the
//! catalog write lock, and swaps inputs for output in one atomic manifest generation.
//!
//! Guarantees encoded here:
//! * every publish installs exactly one complete output (or retires fully dead inputs);
//! * segment byte size, deleted-document fraction and level decide which inputs are chosen;
//! * a published output that crosses the next level's size threshold is eligible for
//!   another plan, but a staged, unpublished output is never read back as an input —
//!   planning always observes the published manifest;
//! * segments and deletes committed while a merge runs are kept: the publish clones
//!   the current manifest instead of a plan-time copy and only removes its own inputs;
//! * snapshots keep their original segment handles, and garbage collection refuses to
//!   run while any snapshot lease or in-flight segment write exists.

use std::collections::BTreeSet;

use crate::analysis::Analyzer;
use crate::catalog::Snapshot;
use crate::catalog::{Catalog, CatalogError, FaultPoint, SegmentMeta};
use crate::model::{Document, Field, Generation};
use crate::postings::{Segment, SegmentId};

/// Highest tier the planner will promote into. Growth is exponential in `level`,
/// so this only guards against pathological policies with tiny thresholds.
pub const MAX_LEVEL: u16 = 20;

/// Tiered merge configuration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MergePolicy {
    /// Size a freshly flushed level-0 segment is expected to reach. A segment at
    /// level `L` that already reaches `target_segment_bytes << L` may be promoted
    /// into `L + 1` without another rewrite.
    pub target_segment_bytes: u64,
    /// Rewrite a segment once the deleted documents reach this fraction of the
    /// documents it was written with. A fully deleted input is retired without
    /// producing an output; a partially deleted one is rewritten to drop its
    /// tombstones from the payload.
    pub deletion_ratio: f64,
    /// Hard cap on inputs coalesced into one output.
    pub max_inputs: usize,
}

impl Default for MergePolicy {
    fn default() -> Self {
        Self {
            target_segment_bytes: 256 * 1024 * 1024,
            deletion_ratio: 0.25,
            max_inputs: 12,
        }
    }
}

impl MergePolicy {
    /// Byte threshold that makes a segment at `level` eligible for promotion to
    /// `level + 1`.
    pub fn promotion_bytes(&self, level: u16) -> u64 {
        let shift = level.min(63) as u32;
        match 1u64.checked_shl(shift) {
            Some(multiplier) => self.target_segment_bytes.saturating_mul(multiplier),
            None => u64::MAX,
        }
    }

    /// Select one input group per level from a published snapshot, lowest level
    /// first. A group is produced when:
    /// * a level holds two or more segments (coalesce them, up to `max_inputs`);
    /// * a level holds one segment whose deleted fraction reached `deletion_ratio`
    ///   (rewrite to drop tombstones);
    /// * a level holds one segment already at or above `promotion_bytes(level)`
    ///   (promote to the next level without rewriting its documents).
    ///
    /// A level-0 singleton below both thresholds is left untouched so later flushes
    /// can join it. The returned groups are advisory: a caller that executes several
    /// must re-plan after each publish, because the output of one level becomes an
    /// input candidate for the next.
    pub fn select(&self, snapshot: &Snapshot) -> Vec<MergeGroup> {
        let mut metas: Vec<&SegmentMeta> = snapshot.manifest().segments.iter().collect();
        metas.sort_by(|a, b| a.level.cmp(&b.level).then_with(|| a.id.cmp(&b.id)));
        let mut groups = Vec::new();
        let mut index = 0;
        while index < metas.len() {
            let level = metas[index].level;
            let start = index;
            while index < metas.len() && metas[index].level == level {
                index += 1;
            }
            let members = &metas[start..index];
            if let Some(group) = self.select_level(snapshot, level, members) {
                groups.push(group);
            }
        }
        groups
    }

    fn select_level(
        &self,
        snapshot: &Snapshot,
        level: u16,
        members: &[&SegmentMeta],
    ) -> Option<MergeGroup> {
        if members.is_empty() || level + 1 > MAX_LEVEL {
            return None;
        }
        let selected: Vec<&SegmentMeta> = if members.len() > 1 {
            members
                .iter()
                .copied()
                .take(self.max_inputs.max(1))
                .collect()
        } else {
            let only = members[0];
            let deletion_eligible = self.deleted_fraction(snapshot, only) >= self.deletion_ratio;
            let promotion_eligible = only.bytes >= self.promotion_bytes(level);
            if !deletion_eligible && !promotion_eligible {
                return None;
            }
            vec![only]
        };
        let ids: BTreeSet<SegmentId> = selected.iter().map(|m| m.id).collect();
        // A lone segment that only needs promotion keeps its file and documents;
        // it is relabelled into the next level without a rewrite. A lone segment
        // that has accumulating tombstones must be rewritten to drop them.
        let rewrite = match (members.len(), selected.len()) {
            (1, 1) => self.deleted_fraction(snapshot, members[0]) >= self.deletion_ratio,
            _ => true,
        };
        let input_bytes = selected.iter().map(|m| m.bytes).sum();
        let expected_live_documents = selected
            .iter()
            .map(|meta| self.live_in(snapshot, meta.id))
            .sum();
        Some(MergeGroup {
            input_level: level,
            output_level: level + 1,
            inputs: ids,
            input_bytes,
            expected_live_documents,
            rewrite,
        })
    }

    fn live_in(&self, snapshot: &Snapshot, id: SegmentId) -> usize {
        snapshot
            .segment(id)
            .map(|segment| {
                segment
                    .docs
                    .iter()
                    .filter(|doc| snapshot.is_live(&doc.key))
                    .count()
            })
            .unwrap_or(0)
    }

    fn deleted_fraction(&self, snapshot: &Snapshot, meta: &SegmentMeta) -> f64 {
        let total = meta.docs as f64;
        if total == 0.0 {
            0.0
        } else {
            (meta.docs as usize).saturating_sub(self.live_in(snapshot, meta.id)) as f64 / total
        }
    }
}

/// One coalesced output proposed by the policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergeGroup {
    pub input_level: u16,
    pub output_level: u16,
    pub inputs: BTreeSet<SegmentId>,
    /// Combined on-disk bytes of the inputs.
    pub input_bytes: u64,
    pub expected_live_documents: usize,
    /// `false` means the sole input already crosses the promotion threshold and
    /// only its level needs to change; no new segment file is written.
    pub rewrite: bool,
}

/// A concrete merge that `Merger::execute` can publish.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergePlan {
    pub base_generation: Generation,
    pub inputs: BTreeSet<SegmentId>,
    pub expected_live_documents: usize,
    pub input_level: u16,
    pub output_level: u16,
    pub rewrite: bool,
    /// Policy plans accept deletions that land between planning and execution:
    /// a deleted document simply disappears from the rewritten output while its
    /// tombstone stays in the manifest. Legacy whole-index plans keep the strict
    /// live-set check so a stale plan is reported rather than silently merged.
    pub tolerate_live_drift: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergeReceipt {
    pub old_generation: Generation,
    pub new_generation: Generation,
    pub retired_segments: BTreeSet<SegmentId>,
    /// New segment id, or the promoted id when `rewrite` was false. `0` means
    /// every input was fully deleted and only retirement was published.
    pub output_segment: SegmentId,
    pub live_documents: usize,
    pub input_level: u16,
    pub output_level: u16,
    pub rewritten: bool,
}

pub struct Merger {
    catalog: Catalog,
    policy: MergePolicy,
}

impl Merger {
    pub fn new(catalog: Catalog) -> Self {
        Self {
            catalog,
            policy: MergePolicy::default(),
        }
    }

    pub fn with_policy(catalog: Catalog, policy: MergePolicy) -> Self {
        Self { catalog, policy }
    }

    pub fn policy(&self) -> &MergePolicy {
        &self.policy
    }

    /// Full merge of every active segment (legacy entry point). Merging is still
    /// one complete output per publish and performs the rewrite before taking the
    /// catalog write lock.
    pub fn plan_all(&self) -> Option<MergePlan> {
        let snapshot = self.catalog.snapshot();
        let inputs: BTreeSet<_> = snapshot.manifest().segments.iter().map(|m| m.id).collect();
        if inputs.len() < 2 {
            return None;
        }
        let input_level = snapshot
            .manifest()
            .segments
            .iter()
            .map(|m| m.level)
            .max()
            .unwrap_or(0);
        Some(MergePlan {
            base_generation: snapshot.generation(),
            inputs,
            expected_live_documents: snapshot.live_documents().count(),
            input_level,
            output_level: input_level.saturating_add(1).min(MAX_LEVEL),
            rewrite: true,
            tolerate_live_drift: false,
        })
    }

    /// Policy plans against the current published generation, lowest level first.
    /// Executing several requires re-planning after each publish so an output
    /// that crossed the next threshold is visible as a published input.
    pub fn plans(&self) -> Vec<MergePlan> {
        let snapshot = self.catalog.snapshot();
        let base_generation = snapshot.generation();
        self.policy
            .select(&snapshot)
            .into_iter()
            .filter(|group| !group.inputs.is_empty())
            .map(|group| MergePlan {
                base_generation,
                inputs: group.inputs,
                expected_live_documents: group.expected_live_documents,
                input_level: group.input_level,
                output_level: group.output_level,
                rewrite: group.rewrite,
                tolerate_live_drift: true,
            })
            .collect()
    }

    /// Next policy plan, or `None` when no level qualifies.
    pub fn plan(&self) -> Option<MergePlan> {
        self.plans().into_iter().next()
    }

    pub fn execute(&self, plan: MergePlan) -> Result<MergeReceipt, CatalogError> {
        self.execute_with_fault(plan, FaultPoint::None)
    }

    /// Runs one policy plan and publishes at most one complete result.
    pub fn merge_once(&self) -> Result<Option<MergeReceipt>, CatalogError> {
        self.merge_once_with_fault(FaultPoint::None)
    }

    pub fn merge_once_with_fault(
        &self,
        fault: FaultPoint,
    ) -> Result<Option<MergeReceipt>, CatalogError> {
        match self.plan() {
            Some(plan) => self.execute_with_fault(plan, fault).map(Some),
            None => Ok(None),
        }
    }

    /// Repeatedly plan and execute until no level qualifies. Every publish sees
    /// the manifest produced by the previous one, so an oversized level-1 output
    /// can be planned into level 2 while a staged output never acts as input.
    pub fn compact(&self) -> Result<Vec<MergeReceipt>, CatalogError> {
        let mut receipts = Vec::new();
        for _ in 0..10_000 {
            match self.merge_once()? {
                Some(receipt) => receipts.push(receipt),
                None => return Ok(receipts),
            }
        }
        Err(CatalogError::Conflict(
            "compaction exceeded its step budget".into(),
        ))
    }

    pub fn execute_with_fault(
        &self,
        plan: MergePlan,
        fault: FaultPoint,
    ) -> Result<MergeReceipt, CatalogError> {
        let snapshot = self.catalog.snapshot();
        let active: BTreeSet<_> = snapshot.manifest().segments.iter().map(|m| m.id).collect();
        if !plan.inputs.is_subset(&active) {
            return Err(CatalogError::Conflict(
                "merge input segment is no longer active".into(),
            ));
        }
        let live_now: usize = snapshot
            .segments()
            .filter(|s| plan.inputs.contains(&s.id))
            .flat_map(|s| s.docs.iter())
            .filter(|doc| snapshot.is_live(&doc.key))
            .count();
        if live_now > plan.expected_live_documents
            || (!plan.tolerate_live_drift && live_now != plan.expected_live_documents)
        {
            return Err(CatalogError::Conflict(
                "live document set changed while planning merge".into(),
            ));
        }

        if !plan.rewrite {
            // Representation-only promotion: the published segment file is kept,
            // only its level advances. Validate without touching document data.
            let id = *plan
                .inputs
                .iter()
                .next()
                .ok_or_else(|| CatalogError::Invalid("promotion plan has no input".into()))?;
            if plan.inputs.len() != 1 {
                return Err(CatalogError::Invalid(
                    "promotion plan must name exactly one segment".into(),
                ));
            }
            drop(snapshot);
            let new_generation = self
                .catalog
                .publish_promoted(id, plan.output_level, fault)?;
            return Ok(MergeReceipt {
                old_generation: plan.base_generation,
                new_generation,
                retired_segments: BTreeSet::new(),
                output_segment: id,
                live_documents: plan.expected_live_documents,
                input_level: plan.input_level,
                output_level: plan.output_level,
                rewritten: false,
            });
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

        // Keep the id reservation (and thus the in-flight-write guard) alive
        // until the publish succeeds. Dropping it earlier would let a concurrent
        // garbage collection reclaim this staged file before it is referenced.
        let mut reservation = None;
        let prepared = if docs.is_empty() {
            None
        } else {
            let guard = self.catalog.reserve_segment_id();
            let id = guard.id();
            let segment =
                Segment::build(id, docs, &Analyzer::v2()).map_err(CatalogError::Invalid)?;
            let prepared = self.catalog.write_segment_file(&segment)?;
            if fault == FaultPoint::AfterSegmentSync {
                return Err(CatalogError::Injected(fault));
            }
            reservation = Some(guard);
            Some(prepared)
        };
        drop(snapshot);

        let output_segment = prepared.as_ref().map(|p| p.id()).unwrap_or_default();
        let produced_live_documents = prepared.as_ref().map(|p| p.documents()).unwrap_or_default();
        let new_generation =
            self.catalog
                .publish_merged(prepared, plan.output_level, &plan.inputs, fault)?;
        drop(reservation);
        Ok(MergeReceipt {
            old_generation: plan.base_generation,
            new_generation,
            retired_segments: plan.inputs,
            output_segment,
            live_documents: produced_live_documents,
            input_level: plan.input_level,
            output_level: plan.output_level,
            rewritten: true,
        })
    }
}

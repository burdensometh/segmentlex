//! Verifiable block-max component statistics for per-block score upper bounds.
//!
//! Documents in a [`Segment`] are partitioned into fixed-width blocks by their
//! local ordinals. For every posting list (one field/term pair) the index keeps
//! the extremal *score components* of the postings falling in each block:
//!
//! * `max_frequency` — the largest within-field term frequency, which
//!   dominates the TF-saturation factor of BM25;
//! * `min_field_length` / `max_field_length` — the smallest/largest field
//!   token counts, which bracket the length-normalization factor for both
//!   non-negative and negative boosts.
//!
//! These are pure derivations of the immutable segment contents, so deletions,
//! merged segments and legacy v1/v2 files never invalidate them: a block whose
//! postings were all deleted simply produces a looser (still valid) bound.
//! Query-time quantities (live corpus size, document frequency, boost, average
//! field length) are deliberately not stored here; the bound is assembled from
//! the current snapshot in [`crate::query`].

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{PostingKey, Segment};

/// Number of consecutive document ordinals per block.
pub const BLOCK_SIZE: u32 = 32;

/// Extremal score components of one posting list inside one block.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BlockComponents {
    /// Largest term frequency of any posting in the block; zero if absent.
    pub max_frequency: u32,
    /// Smallest term frequency; needed because a negative boost turns the
    /// BM25 contribution negative, whose supremum sits at the smallest TF.
    pub min_frequency: u32,
    /// Smallest field token count among the block's postings.
    pub min_field_length: u32,
    /// Largest field token count among the block's postings.
    pub max_field_length: u32,
}

impl BlockComponents {
    fn update(&mut self, frequency: u32, field_length: u32) {
        if self.max_frequency == 0 {
            self.max_frequency = frequency;
            self.min_frequency = frequency;
            self.min_field_length = field_length;
            self.max_field_length = field_length;
        } else {
            self.max_frequency = self.max_frequency.max(frequency);
            self.min_frequency = self.min_frequency.min(frequency);
            self.min_field_length = self.min_field_length.min(field_length);
            self.max_field_length = self.max_field_length.max(field_length);
        }
    }
}

/// Block-max view of a whole segment. `blocks[list_index][block_index]`
/// aligns with [`Segment::postings`] iteration order and ordinal blocks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockMaxIndex {
    pub block_size: u32,
    pub block_count: usize,
    blocks: Vec<Vec<BlockComponents>>,
    keys: Vec<PostingKey>,
    lookup: BTreeMap<PostingKey, usize>,
}

impl BlockMaxIndex {
    /// Empty placeholder used while a segment is being assembled.
    pub(crate) fn empty() -> Self {
        Self {
            block_size: BLOCK_SIZE,
            block_count: 0,
            blocks: Vec::new(),
            keys: Vec::new(),
            lookup: BTreeMap::new(),
        }
    }

    /// Builds the block-max index from the immutable segment contents.
    pub fn build(segment: &Segment) -> Arc<Self> {
        let block_size = BLOCK_SIZE;
        let block_count = block_index(segment.docs.len() as u32, block_size) + 1;
        let mut blocks = Vec::with_capacity(segment.postings.len());
        let mut keys = Vec::with_capacity(segment.postings.len());
        let mut lookup = BTreeMap::new();
        for (list_index, (key, list)) in segment.postings.iter().enumerate() {
            let mut per_block = vec![BlockComponents::default(); block_count];
            for posting in list {
                let field_length = segment
                    .document(posting.doc)
                    .and_then(|doc| doc.field_stats.get(&key.field))
                    .map(|stats| stats.token_count)
                    .unwrap_or(0);
                per_block[block_index(posting.doc, block_size) as usize]
                    .update(posting.frequency(), field_length);
            }
            lookup.insert(key.clone(), list_index);
            keys.push(key.clone());
            blocks.push(per_block);
        }
        Arc::new(Self {
            block_size,
            block_count,
            blocks,
            keys,
            lookup,
        })
    }

    /// Block ordinal of a document ordinal.
    pub fn block_of(&self, doc: u32) -> usize {
        block_index(doc, self.block_size)
    }

    /// Extremal components of a field/term posting list inside `block`,
    /// or the zeroed default when the list has no posting in the block.
    pub fn components(&self, key: &PostingKey, block: usize) -> BlockComponents {
        self.lookup
            .get(key)
            .and_then(|index| self.blocks.get(*index))
            .and_then(|per_block| per_block.get(block))
            .copied()
            .unwrap_or_default()
    }

    pub fn keys(&self) -> &[PostingKey] {
        &self.keys
    }
}

fn block_index(doc: u32, block_size: u32) -> usize {
    (doc / block_size) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::Analyzer;
    use crate::model::{Document, Field};

    fn segment() -> Segment {
        let docs = (0..(BLOCK_SIZE * 2 + 5))
            .map(|i| {
                // Vary field lengths so min/max statistics differ per block.
                let repeat = 1 + (i % 5);
                let body = format!(
                    "{} {}",
                    "alpha ".repeat(repeat as usize),
                    if i % 3 == 0 { "beta" } else { "gamma" }
                );
                Document::new(format!("d{i}"), vec![Field::new("body", body)])
            })
            .collect();
        Segment::build(7, docs, &Analyzer::v2()).unwrap()
    }

    #[test]
    fn blocks_partition_ordinals() {
        let segment = segment();
        let index = BlockMaxIndex::build(&segment);
        assert_eq!(index.block_size, BLOCK_SIZE);
        assert_eq!(index.block_count, 3);
        assert_eq!(index.block_of(0), 0);
        assert_eq!(index.block_of(BLOCK_SIZE - 1), 0);
        assert_eq!(index.block_of(BLOCK_SIZE), 1);
        assert_eq!(index.block_of(segment.docs.len() as u32 - 1), 2);
    }

    #[test]
    fn components_match_posting_extrema() {
        let segment = segment();
        let index = BlockMaxIndex::build(&segment);
        for (key, list) in &segment.postings {
            for block in 0..index.block_count {
                let mut expected = BlockComponents::default();
                for posting in list {
                    if index.block_of(posting.doc) != block {
                        continue;
                    }
                    let length = segment
                        .document(posting.doc)
                        .and_then(|doc| doc.field_stats.get(&key.field))
                        .map(|s| s.token_count)
                        .unwrap_or(0);
                    expected.update(posting.frequency(), length);
                }
                assert_eq!(index.components(key, block), expected);
            }
        }
    }

    #[test]
    fn unknown_list_and_block_default_to_zero() {
        let segment = segment();
        let index = BlockMaxIndex::build(&segment);
        let missing = PostingKey {
            field: "body".into(),
            term: "no-such-term".into(),
        };
        assert_eq!(index.components(&missing, 0), BlockComponents::default());
        let key = index.keys()[0].clone();
        assert_eq!(
            index.components(&key, index.block_count + 3),
            BlockComponents::default()
        );
    }

    #[test]
    fn empty_posting_blocks_stay_verifiably_zero() {
        let segment = segment();
        let index = BlockMaxIndex::build(&segment);
        // Every posting list must report zeroed components on blocks it does
        // not touch, while each block it touches records a positive frequency.
        for (key, list) in &segment.postings {
            let occupied_blocks = list
                .iter()
                .map(|posting| index.block_of(posting.doc))
                .collect::<std::collections::BTreeSet<_>>();
            for block in 0..index.block_count {
                let components = index.components(key, block);
                if occupied_blocks.contains(&block) {
                    assert!(components.max_frequency > 0);
                    assert!(components.min_frequency > 0);
                    assert!(components.min_field_length <= components.max_field_length);
                } else {
                    assert_eq!(components, BlockComponents::default());
                }
            }
        }
    }
}

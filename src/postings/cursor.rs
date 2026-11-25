//! Ordered posting cursors and independently testable sparse intersections.

use super::Posting;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CursorStats {
    pub postings_examined: usize,
    pub seeks: usize,
    pub skipped: usize,
}

pub struct DocCursor<'a> {
    postings: &'a [Posting],
    index: usize,
    block: usize,
    stats: CursorStats,
}

impl<'a> DocCursor<'a> {
    pub fn new(postings: &'a [Posting]) -> Self {
        let block = postings.len().clamp(1, 8);
        Self {
            postings,
            index: 0,
            block,
            stats: CursorStats::default(),
        }
    }

    pub fn current(&self) -> Option<&'a Posting> {
        self.postings.get(self.index)
    }
    pub fn doc(&self) -> Option<u32> {
        self.current().map(|p| p.doc)
    }
    pub fn exhausted(&self) -> bool {
        self.index >= self.postings.len()
    }
    pub fn stats(&self) -> CursorStats {
        self.stats
    }

    pub fn advance(&mut self) -> Option<&'a Posting> {
        if self.index < self.postings.len() {
            self.index += 1;
            self.stats.postings_examined += 1;
        }
        self.current()
    }

    /// Moves to the first document ordinal greater than or equal to `target`.
    /// Coarse square-root blocks are skipped first; the final block is scanned
    /// so callers can observe bounded work without depending on an on-disk
    /// skip representation.
    pub fn seek(&mut self, target: u32) -> Option<&'a Posting> {
        self.stats.seeks += 1;
        while self.index + self.block < self.postings.len()
            && self.postings[self.index + self.block].doc < target
        {
            self.index += self.block;
            self.stats.skipped += self.block;
        }
        while let Some(posting) = self.current() {
            self.stats.postings_examined += 1;
            if posting.doc >= target {
                return Some(posting);
            }
            self.index += 1;
        }
        None
    }
}

pub fn intersect(lists: &[&[Posting]]) -> (Vec<u32>, CursorStats) {
    if lists.is_empty() {
        return (Vec::new(), CursorStats::default());
    }
    if lists.iter().any(|list| list.is_empty()) {
        return (Vec::new(), CursorStats::default());
    }
    let mut order: Vec<_> = (0..lists.len()).collect();
    order.sort_by_key(|idx| lists[*idx].len());
    let mut cursors: Vec<_> = order
        .iter()
        .map(|idx| DocCursor::new(lists[*idx]))
        .collect();
    let mut out = Vec::new();
    loop {
        let Some(candidate) = cursors[0].doc() else {
            break;
        };
        let mut largest = candidate;
        let mut all_equal = true;
        let mut exhausted = false;
        for cursor in &mut cursors[1..] {
            match cursor.seek(candidate) {
                Some(posting) if posting.doc == candidate => {}
                Some(posting) => {
                    largest = largest.max(posting.doc);
                    all_equal = false;
                }
                None => {
                    exhausted = true;
                    break;
                }
            }
        }
        if exhausted {
            return (out, sum_stats(&cursors));
        }
        if all_equal {
            out.push(candidate);
            cursors[0].advance();
        } else {
            cursors[0].seek(largest);
        }
    }
    (out, sum_stats(&cursors))
}

pub fn union(lists: &[&[Posting]]) -> (Vec<u32>, CursorStats) {
    let mut cursors: Vec<_> = lists.iter().map(|list| DocCursor::new(list)).collect();
    let mut out = Vec::new();
    loop {
        let Some(next) = cursors.iter().filter_map(DocCursor::doc).min() else {
            break;
        };
        out.push(next);
        for cursor in &mut cursors {
            if cursor.doc() == Some(next) {
                cursor.advance();
            }
        }
    }
    (out, sum_stats(&cursors))
}

fn sum_stats(cursors: &[DocCursor<'_>]) -> CursorStats {
    cursors
        .iter()
        .fold(CursorStats::default(), |mut total, cursor| {
            let value = cursor.stats();
            total.postings_examined += value.postings_examined;
            total.seeks += value.seeks;
            total.skipped += value.skipped;
            total
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn posting(doc: u32) -> Posting {
        Posting {
            doc,
            positions: vec![0],
            offsets: vec![],
        }
    }
    #[test]
    fn sparse_intersection_is_exact() {
        let a = (0..1000).step_by(2).map(posting).collect::<Vec<_>>();
        let b = (0..1000).step_by(17).map(posting).collect::<Vec<_>>();
        let (actual, stats) = intersect(&[&a, &b]);
        let expected = (0..1000)
            .filter(|n| n % 2 == 0 && n % 17 == 0)
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
        assert!(stats.skipped > 0);
    }
    #[test]
    fn union_is_sorted_and_unique() {
        let a = vec![posting(1), posting(4)];
        let b = vec![posting(1), posting(2)];
        assert_eq!(union(&[&a, &b]).0, vec![1, 2, 4]);
    }
}

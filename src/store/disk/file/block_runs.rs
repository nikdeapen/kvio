use std::collections::BTreeMap;
use std::ops::Range;

/// A set of blocks, kept as runs of blocks in a row.
///
/// # Note
/// - Two runs never touch. A run that joins two runs makes them one.
/// - The blocks are in regions of a fixed number of blocks. A run is of the region it starts in.
/// - A region with a run of two blocks or more has a bound on the length of its longest run.
/// - So a search for blocks in a row only looks at the runs of the regions that may have them.
#[derive(Clone, Debug, Default)]
pub(crate) struct BlockRuns {
    /// The block after each run, by the run's first block.
    runs: BTreeMap<u64, u64>,

    /// A number of blocks that no run of a region is longer than, by the region's number.
    ///
    /// # Note
    /// - A region without one has no run of two blocks or more.
    bounds: BTreeMap<u64, u64>,

    /// The total number of blocks across all runs.
    blocks: u64,
}

impl BlockRuns {
    //! Constants

    /// The number of blocks of a region.
    const REGION: u64 = 1 << 14;
}

impl PartialEq for BlockRuns {
    fn eq(&self, other: &Self) -> bool {
        self.runs == other.runs
    }
}

impl Eq for BlockRuns {}

impl BlockRuns {
    //! Properties

    /// Gets the number of runs.
    pub(crate) fn len(&self) -> usize {
        self.runs.len()
    }

    /// Gets the total number of blocks across all runs.
    pub(crate) fn blocks(&self) -> u64 {
        self.blocks
    }

    /// Gets the runs in rising order.
    pub(crate) fn runs(&self) -> impl ExactSizeIterator<Item = Range<u64>> + '_ {
        self.runs.iter().map(|(start, end)| *start..*end)
    }

    /// Gets the last run.
    pub(crate) fn last(&self) -> Option<Range<u64>> {
        self.runs.last_key_value().map(|(start, end)| *start..*end)
    }

    /// Checks if the set has a block of the `run`.
    pub(crate) fn is_overlapping(&self, run: &Range<u64>) -> bool {
        let before = self.runs.range(..run.end).next_back();
        before.is_some_and(|(_, end)| *end > run.start)
    }

    /// Checks whether each run of two blocks or more is within the bound of its region.
    #[cfg(test)]
    fn is_bounded(&self) -> bool {
        self.runs().all(|run| {
            let bound: Option<&u64> = self.bounds.get(&(run.start / Self::REGION));
            run.end - run.start < 2 || bound.is_some_and(|bound| *bound >= run.end - run.start)
        })
    }
}

impl BlockRuns {
    //! Change

    /// Adds the blocks of the `run`.
    ///
    /// # Panics
    /// - If the set has one of them.
    pub(crate) fn insert(&mut self, run: Range<u64>) {
        debug_assert!(!self.is_overlapping(&run));

        self.blocks += run.end - run.start;
        let start: u64 = match self.runs.range(..run.start).next_back() {
            Some((start, end)) if *end == run.start => *start,
            _ => run.start,
        };
        let end: u64 = self.runs.remove(&run.end).unwrap_or(run.end);
        self.put(start..end);
    }

    /// Puts the `run` among the runs, within the bound of its region.
    fn put(&mut self, run: Range<u64>) {
        self.runs.insert(run.start, run.end);
        let len: u64 = run.end - run.start;
        if len >= 2 {
            let bound: &mut u64 = self.bounds.entry(run.start / Self::REGION).or_default();
            *bound = len.max(*bound);
        }
    }

    /// Adds the blocks of the `run` that the set doesn't have.
    pub(crate) fn add(&mut self, run: Range<u64>) {
        if run.start < run.end {
            self.remove(run.clone());
            self.insert(run);
        }
    }

    /// Removes the blocks of the `run` that the set has.
    pub(crate) fn remove(&mut self, run: Range<u64>) {
        if run.is_empty() {
            return;
        }
        let overlaps: Vec<(u64, u64)> = self
            .runs
            .range(..run.end)
            .rev()
            .take_while(|(_, end)| **end > run.start)
            .map(|(start, end)| (*start, *end))
            .collect();
        for (start, end) in overlaps {
            self.runs.remove(&start);
            let cut_start: u64 = start.max(run.start);
            let cut_end: u64 = end.min(run.end);
            self.blocks -= cut_end - cut_start;
            if start < run.start {
                self.put(start..run.start);
            }
            if end > run.end {
                self.put(run.end..end);
            }
        }
    }

    /// Removes `len` blocks in a row from the lowest run that has them, and gives the first one.
    pub(crate) fn take_run(&mut self, len: u64) -> Option<u64> {
        let start: u64 = self.find_run(len)?;
        self.remove(start..start + len);
        Some(start)
    }

    /// Gets the first block of the lowest run that has `len` blocks or more.
    ///
    /// # Note
    /// - It looks at the runs of a region only if the region's bound is that long.
    /// - The bound of a region without such a run gets as low as its longest run is.
    pub(crate) fn find_run(&mut self, len: u64) -> Option<u64> {
        if len < 2 {
            return self.runs.first_key_value().map(|(start, _)| *start);
        }
        let mut next: u64 = 0;
        loop {
            let mut bounds = self.bounds.range(next..);
            let region: u64 = *bounds.find(|(_, bound)| **bound >= len)?.0;
            match self.find_in(region, len) {
                Ok(start) => return Some(start),
                Err(longest) => self.set_bound(region, longest),
            }
            next = region + 1;
        }
    }

    /// Gets the first block of the lowest run of the `region` that has `len` blocks or more.
    ///
    /// # Errors
    /// - The length of the region's longest run, if no run of the region is that long.
    fn find_in(&self, region: u64, len: u64) -> Result<u64, u64> {
        let mut longest: u64 = 0;
        for (start, end) in self
            .runs
            .range(region * Self::REGION..(region + 1) * Self::REGION)
        {
            if end - start >= len {
                return Ok(*start);
            }
            longest = longest.max(end - start);
        }
        Err(longest)
    }

    /// Sets the bound of the `region` to the length of its `longest` run.
    fn set_bound(&mut self, region: u64, longest: u64) {
        if longest >= 2 {
            self.bounds.insert(region, longest);
        } else {
            self.bounds.remove(&region);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::suite::Random;
    use std::collections::BTreeSet;

    /// A run, as its first block and the block after it.
    type Run = (u64, u64);

    /// Makes the set of the `runs`.
    fn set(runs: &[Range<u64>]) -> BlockRuns {
        let mut set: BlockRuns = BlockRuns::default();
        for run in runs {
            set.insert(run.clone());
        }
        set
    }

    /// Gets the runs of the `set`, each as its first block and the block after it.
    fn runs(set: &BlockRuns) -> Vec<Run> {
        set.runs().map(|run| (run.start, run.end)).collect()
    }

    #[test]
    fn insert_joins_runs() {
        let mut set: BlockRuns = set(&[5..6, 3..4, 9..12]);
        assert_eq!(runs(&set), [(3, 4), (5, 6), (9, 12)]);
        set.insert(4..5);
        assert_eq!(runs(&set), [(3, 6), (9, 12)]);
        set.insert(6..9);
        assert_eq!(runs(&set), [(3, 12)]);
        assert_eq!(set.last(), Some(3..12));
    }

    #[test]
    fn add_joins_runs() {
        let test_cases: &[(Range<u64>, &[Run])] = &[
            (0..2, &[(0, 2), (3, 6), (9, 12)]),
            (0..3, &[(0, 6), (9, 12)]),
            (4..5, &[(3, 6), (9, 12)]),
            (5..10, &[(3, 12)]),
            (6..9, &[(3, 12)]),
            (1..20, &[(1, 20)]),
            (7..7, &[(3, 6), (9, 12)]),
        ];
        for (run, expected) in test_cases {
            let mut set: BlockRuns = set(&[3..6, 9..12]);
            set.add(run.clone());
            assert_eq!(runs(&set), *expected, "run: {run:?}");
        }
    }

    #[test]
    fn is_overlapping() {
        let set: BlockRuns = set(&[3..6, 9..12]);
        let test_cases: &[(Range<u64>, bool)] = &[
            (0..3, false),
            (2..4, true),
            (5..9, true),
            (6..9, false),
            (11..20, true),
            (12..20, false),
        ];
        for (run, expected) in test_cases {
            assert_eq!(set.is_overlapping(run), *expected, "run: {run:?}");
        }
    }

    #[test]
    fn remove_splits_runs() {
        let test_cases: &[(Range<u64>, &[Run])] = &[
            (0..3, &[(3, 6), (9, 12)]),
            (4..5, &[(3, 4), (5, 6), (9, 12)]),
            (3..6, &[(9, 12)]),
            (5..10, &[(3, 5), (10, 12)]),
            (0..20, &[]),
            (4..4, &[(3, 6), (9, 12)]),
        ];
        for (run, expected) in test_cases {
            let mut set: BlockRuns = set(&[3..6, 9..12]);
            set.remove(run.clone());
            assert_eq!(runs(&set), *expected, "run: {run:?}");
        }
    }

    #[test]
    fn take_run_looks_at_the_regions_that_may_have_it() {
        let region: u64 = BlockRuns::REGION;
        let mut set: BlockRuns = set(&[
            1..2,
            4..7,
            region - 2..region + 6,
            2 * region..2 * region + 1,
            3 * region + 5..3 * region + 9,
        ]);
        let bounds = |set: &BlockRuns| -> Vec<Run> { set.bounds.clone().into_iter().collect() };
        assert_eq!(bounds(&set), [(0, 8), (3, 4)]);
        assert_eq!(set.take_run(4), Some(region - 2));
        assert_eq!(bounds(&set), [(0, 8), (1, 4), (3, 4)]);
        let same: BlockRuns = self::set(&set.runs().collect::<Vec<Range<u64>>>());
        assert_eq!(bounds(&same), [(0, 3), (1, 4), (3, 4)]);
        assert_eq!(set, same);
        assert_eq!(set.take_run(5), None);
        assert_eq!(bounds(&set), [(0, 3), (1, 4), (3, 4)]);
        assert_eq!(set.take_run(4), Some(region + 2));
        assert_eq!(set.take_run(4), Some(3 * region + 5));
        assert_eq!(set.take_run(3), Some(4));
        assert_eq!(set.take_run(2), None);
        assert_eq!(bounds(&set), []);
        assert_eq!(runs(&set), [(1, 2), (2 * region, 2 * region + 1)]);
        assert_eq!(set.take_run(1), Some(1));
        assert_eq!(set.take_run(1), Some(2 * region));
        assert_eq!(set.take_run(1), None);
    }

    /// Takes `len` blocks in a row from the lowest run of the `blocks` that has them.
    fn take_from(blocks: &mut BTreeSet<u64>, len: u64) -> Option<u64> {
        let is_run = |start: &u64| (*start..*start + len).all(|block| blocks.contains(&block));
        let start: u64 = blocks.iter().copied().find(is_run)?;
        for block in start..start + len {
            blocks.remove(&block);
        }
        Some(start)
    }

    #[test]
    fn random_changes_match_a_set_of_blocks() {
        let mut random: Random = Random::new(11);
        let (mut set, mut blocks): (BlockRuns, BTreeSet<u64>) = Default::default();
        let (mut taken, mut missed): (usize, usize) = (0, 0);
        for round in 0..20_000 {
            let region: u64 = random.next_below(3) as u64 * BlockRuns::REGION;
            let start: u64 = (region + random.next_below(80) as u64).saturating_sub(40);
            let run: Range<u64> = start..start + random.next_below(6) as u64;
            match random.next_below(4) {
                0 | 1 => {
                    set.add(run.clone());
                    blocks.extend(run);
                }
                2 => {
                    set.remove(run.clone());
                    blocks.retain(|block| !run.contains(block));
                }
                _ => {
                    let len: u64 = 1 + random.next_below(7) as u64;
                    let start: Option<u64> = set.take_run(len);
                    assert_eq!(start, take_from(&mut blocks, len), "round: {round}");
                    taken += usize::from(start.is_some());
                    missed += usize::from(start.is_none());
                }
            }
            assert!(set.is_bounded(), "round: {round}");
            assert_eq!(set.blocks(), blocks.len() as u64, "round: {round}");
            let all: Vec<u64> = set.runs().flatten().collect();
            assert!(all.iter().eq(&blocks), "round: {round}");
        }
        assert!(taken > 1000 && missed > 500, "{taken} {missed}");
    }

    #[test]
    fn take_run_from_the_lowest_that_fits() {
        let mut set: BlockRuns = set(&[2..4, 6..10, 12..15]);
        assert_eq!(set.take_run(3), Some(6));
        assert_eq!(runs(&set), [(2, 4), (9, 10), (12, 15)]);
        assert_eq!(set.take_run(3), Some(12));
        assert_eq!(set.take_run(2), Some(2));
        assert_eq!(set.take_run(2), None);
        assert_eq!(runs(&set), [(9, 10)]);
    }
}

use std::collections::BTreeMap;
use std::ops::Range;

/// A set of blocks, kept as runs of blocks in a row.
///
/// # Note
/// - Two runs never touch. A run that joins two runs makes them one.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub(crate) struct BlockRuns {
    /// The block after each run, by the run's first block.
    runs: BTreeMap<u64, u64>,
}

impl BlockRuns {
    //! Properties

    /// Gets the number of runs.
    pub(crate) fn len(&self) -> usize {
        self.runs.len()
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
}

impl BlockRuns {
    //! Change

    /// Adds the blocks of the `run`.
    ///
    /// # Panics
    /// - If the set has one of them.
    pub(crate) fn insert(&mut self, run: Range<u64>) {
        debug_assert!(!self.is_overlapping(&run));

        let start: u64 = match self.runs.range(..run.start).next_back() {
            Some((start, end)) if *end == run.start => *start,
            _ => run.start,
        };
        let end: u64 = self.runs.remove(&run.end).unwrap_or(run.end);
        self.runs.insert(start, end);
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
            if start < run.start {
                self.runs.insert(start, run.start);
            }
            if end > run.end {
                self.runs.insert(run.end, end);
            }
        }
    }

    /// Removes `len` blocks in a row from the lowest run that has them, and gives the first one.
    pub(crate) fn take_run(&mut self, len: u64) -> Option<u64> {
        let fits = |(start, end): &(&u64, &u64)| **end - **start >= len;
        let (start, _) = self.runs.iter().find(fits)?;
        let start: u64 = *start;
        self.remove(start..start + len);
        Some(start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

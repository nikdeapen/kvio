use crate::disk::ValueRun;
use std::ops::Bound;

/// A step of compaction through the leaves of a [Tree](crate::disk::Tree), in key order.
///
/// # Note
/// - It touches the unchanged pages that have a block at or past its cutoff.
/// - A checkpoint then writes those pages to the lowest free blocks.
/// - It goes through a few leaves at a time, so the tree's lock is held for a short while.
/// - Its cursor is kept from step to step, so a pass through the tree goes on from where it was.
#[derive(Debug)]
pub(crate) struct CompactStep {
    /// The first key of the next leaf to go through, or `None` for the first leaf.
    cursor: Option<Vec<u8>>,

    cutoff: u64,
    leaves: usize,
    budget: usize,
    touched: usize,
    is_pass_done: bool,
    runs: Vec<CompactRun>,
}

/// A large value to move, as its key, its version and its run.
pub(crate) type CompactRun = (Vec<u8>, u64, ValueRun);

impl CompactStep {
    //! Construction

    /// Creates the [CompactStep] that goes on from the leaf of the `cursor`.
    ///
    /// # Note
    /// - It goes through up to `leaves` leaves, and stops once it touched `budget` pages.
    /// - The pages and the large values at or past the `cutoff` block are to be moved.
    pub(crate) fn new(cursor: Option<Vec<u8>>, cutoff: u64, leaves: usize, budget: usize) -> Self {
        Self {
            cursor,
            cutoff,
            leaves,
            budget,
            touched: 0,
            is_pass_done: false,
            runs: Vec::default(),
        }
    }
}

impl CompactStep {
    //! Properties

    /// Gets the block at or past which the pages and the large values are to be moved.
    pub(crate) fn cutoff(&self) -> u64 {
        self.cutoff
    }

    /// Gets the bound of the next leaf to go through.
    pub(crate) fn start(&self) -> Bound<&[u8]> {
        match &self.cursor {
            Some(key) => Bound::Included(key),
            None => Bound::Unbounded,
        }
    }

    /// Checks whether the step went through its leaves, touched its pages, or ended the pass.
    pub(crate) fn is_done(&self) -> bool {
        self.leaves == 0 || self.touched >= self.budget || self.is_pass_done
    }

    /// Gets the number of pages touched.
    pub(crate) fn touched(&self) -> usize {
        self.touched
    }

    /// Checks whether the step went through the last leaf, so the pass through the tree ended.
    pub(crate) fn is_pass_done(&self) -> bool {
        self.is_pass_done
    }

    /// Gets the large values to move, as their key, version and run.
    pub(crate) fn runs_mut(&mut self) -> &mut Vec<CompactRun> {
        &mut self.runs
    }
}

impl CompactStep {
    //! Progress

    /// Counts `pages` more touched pages.
    pub(crate) fn add_touched(&mut self, pages: usize) {
        self.touched += pages;
    }

    /// Ends a leaf, with the first key of the `next` one, or `None` if it was the last leaf.
    pub(crate) fn end_leaf(&mut self, next: Option<Vec<u8>>) {
        self.leaves = self.leaves.saturating_sub(1);
        self.is_pass_done = next.is_none();
        self.cursor = next;
    }
}

impl CompactStep {
    //! Conversions

    /// Converts the step into its cursor and the large values to move.
    pub(crate) fn into_parts(self) -> (Option<Vec<u8>>, Vec<CompactRun>) {
        (self.cursor, self.runs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_is_done_after_its_leaves_its_pages_or_the_last_leaf() {
        let mut step: CompactStep = CompactStep::new(None, 9, 2, 3);
        assert_eq!(step.start(), Bound::Unbounded);
        step.end_leaf(Some(b"b".to_vec()));
        assert!(!step.is_done());
        assert_eq!(step.start(), Bound::Included(b"b".as_slice()));
        step.end_leaf(Some(b"c".to_vec()));
        assert!(step.is_done() && !step.is_pass_done());

        let mut step: CompactStep = CompactStep::new(Some(b"c".to_vec()), 9, 8, 3);
        step.add_touched(3);
        assert!(step.is_done() && !step.is_pass_done());

        let mut step: CompactStep = CompactStep::new(Some(b"c".to_vec()), 9, 8, 3);
        step.end_leaf(None);
        assert!(step.is_done() && step.is_pass_done());
        assert_eq!(step.into_parts().0, None);
    }
}

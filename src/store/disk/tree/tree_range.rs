use crate::disk::{InnerPage, LeafEntry, LeafPage, MissingPage, Page, PageId, PageTable, ValueRun};
use crate::{Direction, IndexEntry};
use std::ops::Bound;

/// The entries of a [Tree](crate::disk::Tree) between two bounds as of a version.
///
/// # Note
/// - They come in a direction.
/// - The range stops at a page that is yet to be read, and gives it as an error.
/// - It doesn't go down to a page whose keys are all past its end.
#[derive(Debug)]
pub(crate) struct TreeRange<'a> {
    pages: &'a PageTable,

    /// The inner pages above the leaf, each with the index of the child the range is in.
    steps: Vec<(&'a InnerPage, usize)>,

    /// The entries of the leaf that the range has yet to give, in key order.
    entries: &'a [LeafEntry],

    /// The bound that the range stops at.
    end: Bound<&'a [u8]>,

    direction: Direction,

    /// The version that the range reads the entries as of.
    version: u64,

    /// The page that the range stopped at, which is yet to be given.
    missing: Option<MissingPage>,
}

impl<'a> TreeRange<'a> {
    //! Construction

    /// Creates the [TreeRange] of the entries under the `root` between the `start` and the `end`.
    ///
    /// # Note
    /// - It reads them as of the `version`, in the `direction`.
    pub(crate) fn new(
        pages: &'a PageTable,
        root: PageId,
        start: Bound<&'a [u8]>,
        end: Bound<&'a [u8]>,
        direction: Direction,
        version: u64,
    ) -> Self {
        let (from, to): (Bound<&[u8]>, Bound<&[u8]>) = match direction {
            Direction::Forward => (start, end),
            Direction::Reverse => (end, start),
        };
        let mut range: Self = Self {
            pages,
            steps: Vec::default(),
            entries: &[],
            end: to,
            direction,
            version,
            missing: None,
        };
        range.missing = range.descend(root, from).err();
        range
    }
}

impl<'a> TreeRange<'a> {
    //! Moves

    /// Goes down from the page with the `id` to the leaf of the entries from the `from` bound on.
    ///
    /// # Errors
    /// - The page on the way down that is yet to be read.
    fn descend(&mut self, mut id: PageId, from: Bound<&[u8]>) -> Result<(), MissingPage> {
        loop {
            match self.pages.page(id)? {
                Page::Inner(inner) => {
                    let index: usize = self.child_index(inner, from);
                    self.steps.push((inner, index));
                    id = inner.children()[index];
                }
                Page::Leaf(leaf) => {
                    self.entries = self.leaf_entries(leaf, from);
                    return Ok(());
                }
            }
        }
    }

    /// Moves to the next leaf in the direction. It gives whether there is one before the end.
    ///
    /// # Errors
    /// - The page on the way to the next leaf that is yet to be read.
    fn next_leaf(&mut self) -> Result<bool, MissingPage> {
        while let Some((inner, index)) = self.steps.pop() {
            let next: Option<usize> = match self.direction {
                Direction::Forward => Some(index + 1).filter(|next| *next < inner.children().len()),
                Direction::Reverse => index.checked_sub(1),
            };
            if let Some(next) = next {
                if self.is_past_end(inner, next) {
                    return Ok(false);
                }
                self.steps.push((inner, next));
                self.descend(inner.children()[next], Bound::Unbounded)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Stops the range, so it gives nothing more.
    fn stop(&mut self) {
        self.steps.clear();
        self.entries = &[];
    }
}

impl<'a> TreeRange<'a> {
    //! Bounds

    /// Gets the index of the child of the `inner` page with the first entry from the `from` bound.
    fn child_index(&self, inner: &InnerPage, from: Bound<&[u8]>) -> usize {
        let keys: &[Vec<u8>] = inner.keys();
        match (self.direction, from) {
            (Direction::Forward, Bound::Unbounded) => 0,
            (Direction::Reverse, Bound::Unbounded) => keys.len(),
            (Direction::Reverse, Bound::Excluded(key)) => {
                keys.partition_point(|separator| separator.as_slice() < key)
            }
            (_, Bound::Included(key) | Bound::Excluded(key)) => inner.child_index(key),
        }
    }

    /// Gets the entries of the `leaf` from the `from` bound on, in the direction.
    fn leaf_entries(&self, leaf: &'a LeafPage, from: Bound<&[u8]>) -> &'a [LeafEntry] {
        let entries: &[LeafEntry] = leaf.entries();
        let below = |key: &[u8], inclusive: bool| {
            entries.partition_point(|entry| match inclusive {
                true => entry.key.as_slice() <= key,
                false => entry.key.as_slice() < key,
            })
        };
        match (self.direction, from) {
            (_, Bound::Unbounded) => entries,
            (Direction::Forward, Bound::Included(key)) => &entries[below(key, false)..],
            (Direction::Forward, Bound::Excluded(key)) => &entries[below(key, true)..],
            (Direction::Reverse, Bound::Included(key)) => &entries[..below(key, true)],
            (Direction::Reverse, Bound::Excluded(key)) => &entries[..below(key, false)],
        }
    }

    /// Checks whether every key of the child at the `index` of the `inner` page is past the end.
    ///
    /// # Note
    /// - A child after the first has keys from the key before it on, and below the key after it.
    fn is_past_end(&self, inner: &InnerPage, index: usize) -> bool {
        match (self.direction, self.end) {
            (_, Bound::Unbounded) => false,
            (Direction::Forward, _) => !self.is_before_end(&inner.keys()[index - 1]),
            (Direction::Reverse, Bound::Included(end) | Bound::Excluded(end)) => {
                inner.keys()[index].as_slice() <= end
            }
        }
    }

    /// Checks whether the `key` comes before the end of the range, in the direction.
    fn is_before_end(&self, key: &[u8]) -> bool {
        match (self.direction, self.end) {
            (_, Bound::Unbounded) => true,
            (Direction::Forward, Bound::Included(end)) => key <= end,
            (Direction::Forward, Bound::Excluded(end)) => key < end,
            (Direction::Reverse, Bound::Included(end)) => key >= end,
            (Direction::Reverse, Bound::Excluded(end)) => key > end,
        }
    }
}

impl<'a> TreeRange<'a> {
    //! Entries

    /// Takes the next entry of the leaves in the direction, even one past the end.
    ///
    /// # Errors
    /// - The page on the way to the next leaf that is yet to be read.
    fn next_entry(&mut self) -> Result<Option<&'a LeafEntry>, MissingPage> {
        loop {
            let next: Option<(&LeafEntry, &[LeafEntry])> = match self.direction {
                Direction::Forward => self.entries.split_first(),
                Direction::Reverse => self.entries.split_last(),
            };
            match next {
                Some((entry, rest)) => {
                    self.entries = rest;
                    return Ok(Some(entry));
                }
                None if self.next_leaf()? => {}
                None => return Ok(None),
            }
        }
    }
}

impl<'a> Iterator for TreeRange<'a> {
    type Item = Result<(&'a [u8], IndexEntry<'a, ValueRun>), MissingPage>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(missing) = self.missing.take() {
            self.stop();
            return Some(Err(missing));
        }
        loop {
            let entry: &LeafEntry = match self.next_entry() {
                Ok(Some(entry)) if self.is_before_end(&entry.key) => entry,
                Ok(_) => break,
                Err(missing) => {
                    self.stop();
                    return Some(Err(missing));
                }
            };
            if let Some(found) = entry.at(self.version) {
                return Some(Ok((entry.key.as_slice(), found)));
            }
        }
        self.stop();
        None
    }
}

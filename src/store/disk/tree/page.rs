use crate::disk::{BlockChain, InnerPage, LeafPage};

/// A page of a [Tree](crate::disk::Tree).
#[derive(Clone, Debug)]
pub(crate) enum Page {
    /// A page of entries.
    Leaf(LeafPage),

    /// A page that leads keys to its child pages.
    Inner(InnerPage),
}

impl Page {
    //! Constants

    /// The bytes of an encoded page before its items: its kind, and its number of items.
    pub(crate) const HEADER_LEN: usize = 5;

    /// The most bytes of an encoded page that fit in a block.
    pub(crate) const MAX_LEN: usize = BlockChain::PART_LEN;

    /// The fewest bytes of an encoded page that has no need to merge with a sibling.
    pub(crate) const MIN_LEN: usize = Self::MAX_LEN / 4;
}

impl Default for Page {
    fn default() -> Self {
        Self::Leaf(LeafPage::default())
    }
}

impl Page {
    //! Properties

    /// Checks whether the page is a leaf.
    pub(crate) fn is_leaf(&self) -> bool {
        matches!(self, Self::Leaf(_))
    }

    /// Gets the length of the encoded page.
    pub(crate) fn encoded_len(&self) -> usize {
        match self {
            Self::Leaf(leaf) => leaf.encoded_len(),
            Self::Inner(inner) => inner.encoded_len(),
        }
    }

    /// Gets the length of the encoded page that a merge of the `right` page would make.
    ///
    /// # Note
    /// - The `key` goes between the children of two inner pages.
    ///
    /// # Panics
    /// - If the pages aren't of the same kind.
    pub(crate) fn merged_len(&self, key: &[u8], right: &Page) -> usize {
        debug_assert_eq!(self.is_leaf(), right.is_leaf());

        let len: usize = self.encoded_len() + right.encoded_len() - Self::HEADER_LEN;
        match self {
            Self::Leaf(_) => len,
            Self::Inner(_) => len + InnerPage::KEY_OVERHEAD + key.len(),
        }
    }
}

impl Page {
    //! Split & Merge

    /// Gets where to split the page into pages that fit in a block.
    ///
    /// # Note
    /// - A cut is the index of the first item of a new page. The cuts rise.
    /// - It gives no cuts if the page fits.
    pub(crate) fn cuts(&self) -> Vec<usize> {
        if self.encoded_len() <= Self::MAX_LEN {
            return Vec::default();
        }
        match self {
            Self::Leaf(leaf) => Self::cuts_of(&leaf.entry_lens(), 1),
            Self::Inner(inner) => Self::cuts_of(&inner.child_lens(), 2),
        }
    }

    /// Gets where to cut items of the `lens` into pages that fit in a block, of about one length.
    ///
    /// # Note
    /// - A page has at least `min_items`, so an item too large to fit can have a page of its own.
    fn cuts_of(lens: &[usize], min_items: usize) -> Vec<usize> {
        let total: usize = Self::HEADER_LEN + lens.iter().sum::<usize>();
        let target: usize = total.div_ceil(total.div_ceil(Self::MAX_LEN));
        let mut cuts: Vec<usize> = Vec::default();
        let (mut first, mut len): (usize, usize) = (0, Self::HEADER_LEN);
        for (index, item) in lens.iter().enumerate() {
            let is_full: bool = len >= target || len + item > Self::MAX_LEN;
            if is_full && index - first >= min_items && lens.len() - index >= min_items {
                cuts.push(index);
                (first, len) = (index, Self::HEADER_LEN);
            }
            len += item;
        }
        cuts
    }

    /// Moves the items from each of the `cuts` on to a new page, and gives the new pages.
    ///
    /// # Note
    /// - Each new page comes with the key that its parent leads to it with.
    ///
    /// # Panics
    /// - If a cut is zero or past the last item, or the cuts don't rise.
    pub(crate) fn split(&mut self, cuts: &[usize]) -> Vec<(Vec<u8>, Page)> {
        match self {
            Self::Leaf(leaf) => Self::wrap(leaf.split(cuts), Self::Leaf),
            Self::Inner(inner) => Self::wrap(inner.split(cuts), Self::Inner),
        }
    }

    /// Makes [Page]s of the `pages` with the `kind`.
    fn wrap<P>(pages: Vec<(Vec<u8>, P)>, kind: fn(P) -> Page) -> Vec<(Vec<u8>, Page)> {
        pages
            .into_iter()
            .map(|(key, page)| (key, kind(page)))
            .collect()
    }

    /// Moves the items of the `right` page to the end of this one.
    ///
    /// # Note
    /// - The `key` goes between the children of two inner pages.
    ///
    /// # Panics
    /// - If the pages aren't of the same kind.
    pub(crate) fn merge(&mut self, key: Vec<u8>, right: Page) {
        debug_assert_eq!(self.is_leaf(), right.is_leaf());

        match (self, right) {
            (Self::Leaf(left), Self::Leaf(right)) => left.merge(right),
            (Self::Inner(left), Self::Inner(right)) => left.merge(key, right),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_of() {
        let max: usize = Page::MAX_LEN;
        let test_cases: &[(&[usize], usize, &[usize])] = &[
            (&[], 1, &[]),
            (&[100; 40], 1, &[]),
            (&[100; 50], 1, &[25]),
            (&[100; 120], 1, &[40, 80]),
            (&[100, max, 100], 1, &[1, 2]),
            (&[max, max], 1, &[1]),
            (&[max], 1, &[]),
            (&[2000, 2000, 100], 1, &[2]),
            (&[8, max], 2, &[]),
            (&[8, 100, max], 2, &[]),
            (&[8, max, 100, 100], 2, &[2]),
        ];
        for (lens, min_items, expected) in test_cases {
            let cuts: Vec<usize> = Page::cuts_of(lens, *min_items);
            assert_eq!(cuts, *expected, "lens: {lens:?}, min_items: {min_items}");
        }
    }
}

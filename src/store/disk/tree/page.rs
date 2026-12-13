use crate::disk::{BlockChain, BlockId, Encoding, InnerPage, LeafPage, NewRun};

/// A page of a [Tree](crate::disk::Tree).
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) enum Page {
    /// A page of entries.
    Leaf(LeafPage),

    /// A page that leads keys to its child pages.
    Inner(InnerPage),
}

impl Page {
    //! Constants

    /// The bytes of an encoded page before its items: its kind, its level, and its number of items.
    pub(crate) const HEADER_LEN: usize = 10;

    /// The highest level of a page. A file can't hold a tree that tall.
    pub(crate) const MAX_LEVEL: u8 = 63;

    /// The most bytes of an encoded page that fit in a block.
    pub(crate) const MAX_LEN: usize = BlockChain::PART_LEN;

    /// The fewest bytes of an encoded page that has no need to merge with a sibling.
    pub(crate) const MIN_LEN: usize = Self::MAX_LEN / 4;

    /// The kind of a leaf.
    const LEAF: u8 = 0;

    /// The kind of an inner page.
    const INNER: u8 = 1;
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

    /// Gets the level: zero for a leaf, and one above its children for an inner page.
    pub(crate) fn level(&self) -> u8 {
        match self {
            Self::Leaf(_) => 0,
            Self::Inner(inner) => inner.level(),
        }
    }

    /// Gets the length of the encoded page.
    pub(crate) fn encoded_len(&self) -> usize {
        match self {
            Self::Leaf(leaf) => leaf.encoded_len(),
            Self::Inner(inner) => inner.encoded_len(),
        }
    }

    /// Gets the number of bytes that the page counts for in memory.
    ///
    /// # Note
    /// - It's the encoded length, and the bytes of a leaf's large values in memory.
    pub(crate) fn memory_len(&self) -> usize {
        match self {
            Self::Leaf(leaf) => leaf.memory_len(),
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
    /// - The `added` key is of the entry that a write just added to a leaf, if one did.
    /// - A leaf is cut at an added entry that was written in key order. See [Page::ordered_cuts].
    /// - So is one with an added entry written in reverse key order. See [Page::reverse_cuts].
    #[cfg(test)]
    pub(crate) fn cuts(&self, added: Option<&[u8]>) -> Vec<usize> {
        if self.encoded_len() <= Self::MAX_LEN {
            return Vec::default();
        }
        self.cuts_over_max(added)
    }

    /// Gets where to split a page that is known to exceed [Page::MAX_LEN].
    pub(crate) fn cuts_over_max(&self, added: Option<&[u8]>) -> Vec<usize> {
        match self {
            Self::Leaf(leaf) => Self::leaf_cuts(leaf, added),
            Self::Inner(inner) => Self::inner_cuts(&inner.child_lens()),
        }
    }

    /// Gets where to cut the `leaf`, which is too large, after a write added the `added` key.
    fn leaf_cuts(leaf: &LeafPage, added: Option<&[u8]>) -> Vec<usize> {
        let lens: Vec<usize> = leaf.entry_lens();
        if let Some(index) = added.and_then(|key| leaf.ordered_index(key)) {
            Self::ordered_cuts(&lens, index)
        } else if let Some(index) = added.and_then(|key| leaf.reverse_index(key)) {
            Self::reverse_cuts(&lens, index)
        } else {
            Self::cuts_of(&lens, 1)
        }
    }

    /// Gets where to cut entries of the `lens`. The one at the `index` was written in key order.
    ///
    /// # Note
    /// - The keys written next come right after the entry, so the cut makes room there.
    /// - The cut is after the entry if the entries up to it fit in a block. They keep their page.
    /// - Else the cut is before the entry, which leaves a full page behind it.
    /// - A part that still doesn't fit is cut into pages of about one length.
    ///
    /// # Panics
    /// - If the `index` is zero, or the entries fit in a block.
    fn ordered_cuts(lens: &[usize], index: usize) -> Vec<usize> {
        let len: usize = Self::HEADER_LEN + lens[..=index].iter().sum::<usize>();
        let cut: usize = index + usize::from(len <= Self::MAX_LEN);
        Self::cuts_with(lens, cut)
    }

    /// Gets where to cut entries of the `lens`. The one at the `index` was written in reverse.
    ///
    /// # Note
    /// - The keys written next come right before the entry, so the cut makes room there.
    /// - The cut is before the entry if the entries from it on fit in a block. They get a new page.
    /// - Else the cut is after the entry, which leaves a full page after it.
    /// - A part that still doesn't fit is cut into pages of about one length.
    ///
    /// # Panics
    /// - If the `index` is of the last entry, or the entries fit in a block.
    fn reverse_cuts(lens: &[usize], index: usize) -> Vec<usize> {
        let len: usize = Self::HEADER_LEN + lens[index..].iter().sum::<usize>();
        let cut: usize = index + usize::from(len > Self::MAX_LEN);
        Self::cuts_with(lens, cut)
    }

    /// Gets where to cut entries of the `lens`, with the `cut` among the cuts.
    ///
    /// # Note
    /// - A part on a side of the cut that doesn't fit is cut into pages of about one length.
    ///
    /// # Panics
    /// - If the `cut` is zero or past the last entry.
    fn cuts_with(lens: &[usize], cut: usize) -> Vec<usize> {
        debug_assert!(cut > 0 && cut < lens.len());

        let mut cuts: Vec<usize> = Self::cuts_of(&lens[..cut], 1);
        cuts.push(cut);
        let after: Vec<usize> = Self::cuts_of(&lens[cut..], 1);
        cuts.extend(after.into_iter().map(|after| cut + after));
        cuts
    }

    /// Gets where to cut children of the `lens` into inner pages that fit in a block.
    ///
    /// # Note
    /// - Each inner page has at least two children.
    /// - Cutting at a child promotes its separator key to the parent, so the new page starts with
    ///   only that child's block id.
    fn inner_cuts(lens: &[usize]) -> Vec<usize> {
        let total: usize = Self::HEADER_LEN + lens.iter().sum::<usize>();
        let target: usize = total.div_ceil(total.div_ceil(Self::MAX_LEN));
        let mut cuts: Vec<usize> = Vec::default();
        let (mut first, mut len): (usize, usize) = (0, Self::HEADER_LEN);
        for (index, &item) in lens.iter().enumerate() {
            let can_cut: bool = index - first >= 2 && lens.len() - index >= 2;
            let last_cut: bool =
                index + 2 == lens.len() && len + item + lens[index + 1] > Self::MAX_LEN;
            let is_full: bool = len >= target || len + item > Self::MAX_LEN || last_cut;
            if is_full && can_cut {
                cuts.push(index);
                (first, len) = (index, Self::HEADER_LEN + InnerPage::CHILD_LEN);
            } else {
                len += item;
            }
        }
        cuts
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
    /// - The `added` key is of the entry that a write just added to a leaf, if one did.
    ///
    /// # Panics
    /// - If a cut is zero or past the last item, or the cuts don't rise.
    pub(crate) fn split(&mut self, cuts: &[usize], added: Option<&[u8]>) -> Vec<(Vec<u8>, Page)> {
        match self {
            Self::Leaf(leaf) => Self::wrap(leaf.split(cuts, added), Self::Leaf),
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

impl Page {
    //! Encoding

    /// Encodes the page, with the first block of each of its `children`.
    ///
    /// # Note
    /// - It's the page's kind, its level, its number of entries or keys, then its items.
    /// - A leaf has no children. A large value of a leaf without a run gets one from the `new_run`.
    ///
    /// # Panics
    /// - If an inner page doesn't have a block for each child.
    pub(crate) fn encode(&self, children: &[BlockId], new_run: &mut NewRun<'_>) -> Vec<u8> {
        let mut buffer: Vec<u8> = Vec::with_capacity(self.encoded_len());
        match self {
            Self::Leaf(leaf) => {
                buffer.extend_from_slice(&[Self::LEAF, 0]);
                Encoding::put_number(&mut buffer, leaf.entries().len() as u64);
                leaf.encode(&mut buffer, new_run);
            }
            Self::Inner(inner) => {
                buffer.extend_from_slice(&[Self::INNER, inner.level()]);
                Encoding::put_number(&mut buffer, inner.keys().len() as u64);
                inner.encode(children, &mut buffer);
            }
        }
        buffer
    }

    /// Decodes the page in the `bytes`.
    ///
    /// # Note
    /// - It gives the page, and the first block of each of its children. See [InnerPage::decode].
    /// - It gives `None` unless the bytes are a whole page, at a level that fits its kind.
    pub(crate) fn decode(mut bytes: &[u8]) -> Option<(Self, Vec<BlockId>)> {
        let kind: u8 = Encoding::take_tag(&mut bytes)?;
        let level: u8 = Encoding::take_tag(&mut bytes)?;
        let count: u64 = Encoding::take_number(&mut bytes)?;
        let decoded: (Self, Vec<BlockId>) = match (kind, level) {
            (Self::LEAF, 0) => (
                Self::Leaf(LeafPage::decode(&mut bytes, count)?),
                Vec::default(),
            ),
            (Self::INNER, 1..=Self::MAX_LEVEL) => {
                let (inner, children): (InnerPage, Vec<BlockId>) =
                    InnerPage::decode(&mut bytes, level, count)?;
                (Self::Inner(inner), children)
            }
            _ => return None,
        };
        bytes.is_empty().then_some(decoded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{PageId, ValueRun};

    /// Gives a run for a large value, which the test has none of.
    fn no_run(_: &[u8], _: u64, _: &[u8]) -> ValueRun {
        panic!("a large value");
    }

    #[test]
    fn encode_then_decode_a_leaf() {
        let mut leaf: LeafPage = LeafPage::default();
        assert!(leaf.write(b"a", 1, Some(b"1".to_vec()), 0, &mut Vec::default()));
        assert!(leaf.write(b"b", 1, Some(b"2".to_vec()), 0, &mut Vec::default()));
        assert!(leaf.write(b"a", 2, None, 0, &mut Vec::default()));
        let page: Page = Page::Leaf(leaf);
        let bytes: Vec<u8> = page.encode(&[], &mut no_run);
        assert_eq!(bytes.len(), page.encoded_len());
        assert_eq!(Page::decode(&bytes), Some((page, Vec::default())));
    }

    #[test]
    fn encode_then_decode_an_inner_page() {
        let mut inner: InnerPage = InnerPage::new(PageId::new(0), 3);
        inner.insert(0, vec![(b"m".to_vec(), PageId::new(1))]);
        let page: Page = Page::Inner(inner);
        let blocks: [BlockId; 2] = [BlockId::new(5), BlockId::new(6)];
        let bytes: Vec<u8> = page.encode(&blocks, &mut no_run);
        assert_eq!(bytes.len(), page.encoded_len());
        let (decoded, children): (Page, Vec<BlockId>) = Page::decode(&bytes).unwrap();
        assert!(matches!(&decoded, Page::Inner(inner) if inner.keys() == [b"m"]));
        assert_eq!((decoded.level(), children), (3, blocks.to_vec()));
    }

    #[test]
    fn decode_a_broken_page() {
        let leaf: Vec<u8> = Page::default().encode(&[], &mut no_run);
        let with_header = |kind: u8, level: u8| [vec![kind, level], leaf[2..].to_vec()].concat();
        let unknown: Vec<u8> = with_header(2, 0);
        let longer: Vec<u8> = [leaf.as_slice(), &[0]].concat();
        let test_cases: &[(&str, &[u8])] = &[
            ("empty", &[]),
            ("short", &leaf[..leaf.len() - 1]),
            ("unknown kind", &unknown),
            ("longer", &longer),
            ("a leaf above level zero", &with_header(Page::LEAF, 1)),
            ("an inner page at level zero", &with_header(Page::INNER, 0)),
            ("too high", &with_header(Page::INNER, Page::MAX_LEVEL + 1)),
        ];
        for (name, bytes) in test_cases {
            assert_eq!(Page::decode(bytes), None, "case: {name}");
        }
        assert!(Page::decode(&leaf).is_some());
    }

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

    #[test]
    fn inner_cuts() {
        let max: usize = Page::MAX_LEN;
        let test_cases: &[(&[usize], &[usize])] = &[
            (&[8, max], &[]),
            (&[8, 100, max], &[]),
            (&[8, max, 100, 100], &[2]),
            (&[8, 1016, 3016, 1016], &[2]),
            (&[8, 100, 100, max, 100, 100], &[3]),
            (&[8, 100, 100, max, 100, 100, 100], &[3]),
        ];
        for (lens, expected) in test_cases {
            let cuts: Vec<usize> = Page::inner_cuts(lens);
            assert_eq!(cuts, *expected, "lens: {lens:?}");
        }
    }

    #[test]
    fn ordered_cuts() {
        let max: usize = Page::MAX_LEN;
        let test_cases: &[(&[usize], usize, &[usize])] = &[
            (&[100; 41], 40, &[40]),
            (&[100; 41], 20, &[21]),
            (&[100; 41], 1, &[2]),
            (&[max, 100], 1, &[1]),
            (&[100, 3900, 3000], 1, &[2]),
            (&[3000, 3900, 1000], 1, &[1, 2]),
            (&[100, max, 100], 1, &[1, 2]),
        ];
        for (lens, index, expected) in test_cases {
            let cuts: Vec<usize> = Page::ordered_cuts(lens, *index);
            assert_eq!(cuts, *expected, "lens: {lens:?}, index: {index}");
        }
    }

    #[test]
    fn reverse_cuts() {
        let max: usize = Page::MAX_LEN;
        let test_cases: &[(&[usize], usize, &[usize])] = &[
            (&[100; 41], 0, &[1]),
            (&[100; 41], 20, &[20]),
            (&[100; 41], 39, &[39]),
            (&[100; 42], 1, &[2]),
            (&[100, max], 0, &[1]),
            (&[3000, 3900, 100], 1, &[1]),
            (&[1000, 3900, 3000], 1, &[1, 2]),
            (&[100, max, 100], 1, &[1, 2]),
        ];
        for (lens, index, expected) in test_cases {
            let cuts: Vec<usize> = Page::reverse_cuts(lens, *index);
            assert_eq!(cuts, *expected, "lens: {lens:?}, index: {index}");
        }
    }

    #[test]
    fn cuts_are_at_an_entry_added_in_reverse_key_order() {
        let mut leaf: LeafPage = LeafPage::default();
        for number in 0..34_u8 {
            let version: u64 = 1 + u64::from(number >= 20);
            assert!(leaf.write(
                &[number],
                version,
                Some(vec![0; 80]),
                0,
                &mut Vec::default()
            ));
        }
        assert!(leaf.write(&[7, 1], 3, Some(vec![0; 80]), 0, &mut Vec::default()));
        assert!(leaf.write(&[7, 0], 4, Some(vec![0; 80]), 0, &mut Vec::default()));
        let page: Page = Page::Leaf(leaf);
        let test_cases: &[(Option<&[u8]>, &[usize])] = &[
            (None, &[18]),
            (Some(&[0]), &[18]),
            (Some(&[5]), &[18]),
            (Some(&[7, 0]), &[8]),
        ];
        for (added, expected) in test_cases {
            assert_eq!(page.cuts(*added), *expected, "added: {added:?}");
        }
    }

    #[test]
    fn cuts_are_at_an_entry_added_in_key_order() {
        let mut leaf: LeafPage = LeafPage::default();
        for number in 0..34_u8 {
            assert!(leaf.write(&[number], 1, Some(vec![0; 80]), 0, &mut Vec::default()));
        }
        assert!(leaf.write(&[7, 0], 2, Some(vec![0; 80]), 0, &mut Vec::default()));
        assert!(leaf.write(&[7, 1], 3, Some(vec![0; 80]), 0, &mut Vec::default()));
        let page: Page = Page::Leaf(leaf);
        let test_cases: &[(Option<&[u8]>, &[usize])] = &[
            (None, &[18]),
            (Some(&[5]), &[18]),
            (Some(&[7, 1]), &[10]),
            (Some(&[33]), &[35]),
        ];
        for (added, expected) in test_cases {
            assert_eq!(page.cuts(*added), *expected, "added: {added:?}");
        }
    }

    #[test]
    fn cuts_are_in_the_middle_for_an_entry_added_between_keys_written_in_an_order() {
        for is_rising in [true, false] {
            let mut leaf: LeafPage = LeafPage::default();
            for number in 0..35_u64 {
                let version: u64 = if is_rising { number + 1 } else { 35 - number };
                let key: [u8; 1] = [number as u8];
                assert!(leaf.write(&key, version, Some(vec![0; 80]), 0, &mut Vec::default()));
            }
            assert!(leaf.write(&[7, 0], 36, Some(vec![0; 80]), 0, &mut Vec::default()));
            let page: Page = Page::Leaf(leaf);
            assert_eq!(page.cuts(Some(&[7, 0])), [18], "is rising: {is_rising}");
        }
    }
}

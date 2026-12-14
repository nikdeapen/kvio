use crate::disk::{BlockId, Encoding, KeyHints, Page, PageId, StoreHeader};

/// A page of a [Tree](crate::disk::Tree) that leads each key to one of its child pages.
///
/// # Note
/// - It has one more child than keys. A key is between the two children around it.
/// - Each key is above every key of the child before it, and at most each key of the child after.
/// - Its level is one above its children's. A leaf's level is zero.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct InnerPage {
    level: u8,
    keys: Vec<Vec<u8>>,
    hints: KeyHints,
    children: Vec<PageId>,
    keys_encoded_len: usize,
}

impl InnerPage {
    //! Constants

    /// The bytes of an encoded child.
    pub(crate) const CHILD_LEN: usize = 8;

    /// The bytes of an encoded key besides the key: its length.
    pub(crate) const KEY_OVERHEAD: usize = 8;

    /// The fewest bytes one key and its trailing child occupy.
    const MIN_ITEM_LEN: usize = Self::KEY_OVERHEAD + Self::CHILD_LEN;
}

impl InnerPage {
    //! Construction

    /// Creates the [InnerPage] at the `level` with only the `child`.
    ///
    /// # Panics
    /// - If the `level` is zero, or past the highest one. See [Page::MAX_LEVEL].
    pub(crate) fn new(child: PageId, level: u8) -> Self {
        debug_assert!(level > 0 && level <= Page::MAX_LEVEL);

        Self {
            level,
            keys: Vec::default(),
            hints: KeyHints::default(),
            children: vec![child],
            keys_encoded_len: 0,
        }
    }

    /// Gets the hints of the `keys`.
    fn hints_of(keys: &[Vec<u8>]) -> KeyHints {
        KeyHints::of(keys.len(), |index| &keys[index])
    }

    /// Sums the encoded byte length of all separator `keys`.
    fn sum_keys_len(keys: &[Vec<u8>]) -> usize {
        keys.iter().map(|key| Self::KEY_OVERHEAD + key.len()).sum()
    }
}

impl InnerPage {
    //! Properties

    /// Gets the level.
    pub(crate) fn level(&self) -> u8 {
        self.level
    }

    /// Gets the keys.
    pub(crate) fn keys(&self) -> &[Vec<u8>] {
        &self.keys
    }

    /// Gets the children.
    pub(crate) fn children(&self) -> &[PageId] {
        &self.children
    }

    /// Gets the index of the child that the `key` goes to.
    pub(crate) fn child_index(&self, key: &[u8]) -> usize {
        match self
            .hints
            .search(self.keys.len(), |index| &self.keys[index], key)
        {
            Ok(index) => index + 1,
            Err(index) => index,
        }
    }

    /// Gets the length of the start that the keys share.
    pub(crate) fn prefix_len(&self) -> usize {
        self.hints.prefix_len()
    }

    /// Gets the start that the keys share.
    pub(crate) fn prefix(&self) -> &[u8] {
        self.keys
            .first()
            .map_or(&[], |first| &first[..self.prefix_len()])
    }

    /// Gets the length of the encoded page.
    pub(crate) fn encoded_len(&self) -> usize {
        let (keys, prefix): (usize, usize) = (self.keys.len(), self.prefix_len());
        let keys_len: usize = Page::truncated_len(self.keys_encoded_len, keys, prefix);
        Page::HEADER_LEN + Self::CHILD_LEN * self.children.len() + keys_len
    }

    /// Gets the length of each encoded child, with the key before it without the prefix.
    pub(crate) fn child_lens(&self) -> Vec<usize> {
        let prefix: usize = self.prefix_len();
        let after = self
            .keys
            .iter()
            .map(|key| Self::KEY_OVERHEAD + key.len() - prefix + Self::CHILD_LEN);
        [Self::CHILD_LEN].into_iter().chain(after).collect()
    }

    /// Gets the length of the encoded page that a merge of the `right` page would make.
    ///
    /// # Note
    /// - The `key` goes between the children of the two pages.
    pub(crate) fn merged_len(&self, key: &[u8], right: &InnerPage) -> usize {
        let first: &[u8] = self.keys.first().map_or(key, Vec::as_slice);
        let last: &[u8] = right.keys.last().map_or(key, Vec::as_slice);
        let prefix: usize = Page::common_len(first, last);
        let full: usize = self.keys_encoded_len + Self::KEY_OVERHEAD + key.len();
        let full: usize = full + right.keys_encoded_len;
        let keys: usize = self.keys.len() + 1 + right.keys.len();
        let children: usize = self.children.len() + right.children.len();
        let keys_len: usize = Page::truncated_len(full, keys, prefix);
        Page::HEADER_LEN + Self::CHILD_LEN * children + keys_len
    }
}

impl InnerPage {
    //! Keys

    /// Gets the shortest key that is above the `left` key and at most the `right` key.
    ///
    /// # Panics
    /// - If the `left` key isn't below the `right` key.
    pub(crate) fn separator(left: &[u8], right: &[u8]) -> Vec<u8> {
        debug_assert!(left < right);

        let common: usize = left
            .iter()
            .zip(right)
            .take_while(|(left, right)| left == right)
            .count();
        right[..common + 1].to_vec()
    }

    /// Gets the lowest of the shortest keys that are above the `left` key and at most the `right`.
    ///
    /// # Panics
    /// - If the `left` key isn't below the `right` key.
    pub(crate) fn low_separator(left: &[u8], right: &[u8]) -> Vec<u8> {
        debug_assert!(left < right);

        let common: usize = left
            .iter()
            .zip(right)
            .take_while(|(left, right)| left == right)
            .count();
        let last: u8 = left.get(common).map_or(0, |byte| byte + 1);
        [&left[..common], &[last]].concat()
    }
}

impl InnerPage {
    //! Change

    /// Adds the `children` with the key before each, after the child at the `index`.
    ///
    /// # Panics
    /// - If the `index` isn't of a child.
    pub(crate) fn insert(&mut self, index: usize, children: Vec<(Vec<u8>, PageId)>) {
        debug_assert!(index < self.children.len());

        let (keys, children): (Vec<Vec<u8>>, Vec<PageId>) = children.into_iter().unzip();
        self.keys_encoded_len += Self::sum_keys_len(&keys);
        self.keys.splice(index..index, keys);
        self.hints = Self::hints_of(&self.keys);
        self.children.splice(index + 1..index + 1, children);
    }

    /// Adds the `child` after the last one.
    ///
    /// # Note
    /// - It is for a page that is read without its children. See [InnerPage::decode].
    pub(crate) fn add_child(&mut self, child: PageId) {
        self.children.push(child);
    }

    /// Removes the child after the one at the `index`, and gives it with the key before it.
    ///
    /// # Panics
    /// - If there is no child after the `index`.
    pub(crate) fn remove(&mut self, index: usize) -> (Vec<u8>, PageId) {
        let key: Vec<u8> = self.keys.remove(index);
        self.hints
            .remove(self.keys.len(), index, |at| &self.keys[at]);
        self.keys_encoded_len -= Self::KEY_OVERHEAD + key.len();
        (key, self.children.remove(index + 1))
    }
}

impl InnerPage {
    //! Split & Merge

    /// Moves the children from each of the `cuts` on to a new page, and gives the new pages.
    ///
    /// # Note
    /// - A cut is the index of the first child of a new page. The cuts rise.
    /// - Each new page comes with the key before its first child, which leaves this page.
    ///
    /// # Panics
    /// - If a cut is zero or past the last child, or the cuts don't rise.
    pub(crate) fn split(&mut self, cuts: &[usize]) -> Vec<(Vec<u8>, InnerPage)> {
        let mut pages: Vec<(Vec<u8>, InnerPage)> = Vec::default();
        for cut in cuts.iter().rev() {
            debug_assert!(*cut > 0 && *cut < self.children.len());

            let children: Vec<PageId> = self.children.split_off(*cut);
            let keys: Vec<Vec<u8>> = self.keys.split_off(*cut);
            let key: Vec<u8> = self.keys.pop().unwrap_or_default();
            let level: u8 = self.level;
            let keys_encoded_len: usize = Self::sum_keys_len(&keys);
            let hints: KeyHints = Self::hints_of(&keys);
            pages.push((
                key,
                InnerPage {
                    level,
                    keys,
                    hints,
                    children,
                    keys_encoded_len,
                },
            ));
        }
        self.keys_encoded_len = Self::sum_keys_len(&self.keys);
        self.hints = Self::hints_of(&self.keys);
        pages.reverse();
        pages
    }

    /// Moves the children of the `right` page to the end of this one, with the `key` between.
    ///
    /// # Panics
    /// - If the pages aren't at the same level.
    pub(crate) fn merge(&mut self, key: Vec<u8>, right: InnerPage) {
        debug_assert_eq!(self.level, right.level);

        self.keys_encoded_len += Self::KEY_OVERHEAD + key.len() + right.keys_encoded_len;
        self.keys.push(key);
        self.keys.extend(right.keys);
        self.hints = Self::hints_of(&self.keys);
        self.children.extend(right.children);
    }
}

impl InnerPage {
    //! Encoding

    /// Appends the encoded page to the `buffer`, with the first block of each of the `children`.
    ///
    /// # Note
    /// - It's the first child, then each key without the prefix, with the child after it.
    /// - The page's header and prefix come before them. See [Page::encode].
    ///
    /// # Panics
    /// - If there isn't a block for each child.
    pub(crate) fn encode(&self, children: &[BlockId], buffer: &mut Vec<u8>) {
        debug_assert_eq!(children.len(), self.children.len());

        let prefix: usize = self.prefix_len();
        Encoding::put_number(buffer, children[0].index());
        for (key, child) in self.keys.iter().zip(&children[1..]) {
            Encoding::put_bytes(buffer, &key[prefix..]);
            Encoding::put_number(buffer, child.index());
        }
    }

    /// Takes the page at the `level` with `count` keys from the front of the `bytes`.
    ///
    /// # Note
    /// - Each key starts with the `prefix`.
    /// - It gives the page without its children, and the first block of each child.
    /// - It gives `None` if the bytes don't start with a whole page whose keys rise.
    pub(crate) fn decode(
        bytes: &mut &[u8],
        level: u8,
        count: u64,
        prefix: &[u8],
    ) -> Option<(Self, Vec<BlockId>)> {
        let first: BlockId = Self::take_block(bytes)?;
        if count > (bytes.len() / Self::MIN_ITEM_LEN) as u64 {
            return None;
        }
        let count: usize = count as usize;
        let mut children: Vec<BlockId> = Vec::with_capacity(count + 1);
        children.push(first);
        let mut keys: Vec<Vec<u8>> = Vec::with_capacity(count);
        for _ in 0..count {
            keys.push([prefix, Encoding::take_slice(bytes)?].concat());
            children.push(Self::take_block(bytes)?);
        }
        if !keys.is_sorted_by(|left, right| left < right) {
            return None;
        }
        let mut sorted: Vec<BlockId> = children.clone();
        sorted.sort_unstable();
        if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
            return None;
        }
        let keys_encoded_len: usize = Self::sum_keys_len(&keys);
        let hints: KeyHints = Self::hints_of(&keys);
        let page: Self = Self {
            level,
            keys,
            hints,
            children: Vec::default(),
            keys_encoded_len,
        };
        Some((page, children))
    }

    /// Takes a block from the front of the `bytes`, unless a file can't have it past the header.
    fn take_block(bytes: &mut &[u8]) -> Option<BlockId> {
        let index: u64 = Encoding::take_number(bytes)?;
        (StoreHeader::END..=BlockId::MAX_INDEX)
            .contains(&index)
            .then(|| BlockId::new(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes a page whose children have the ids from zero up, with the `keys` between them.
    fn page(keys: &[&[u8]]) -> InnerPage {
        let mut page: InnerPage = InnerPage::new(PageId::new(0), 1);
        let children = keys
            .iter()
            .enumerate()
            .map(|(index, key)| (key.to_vec(), PageId::new(index + 1)));
        page.insert(0, children.collect());
        page
    }

    /// A page as the key that leads to it, its keys, and the indexes of its children.
    type Split<'a> = (&'a [u8], Vec<&'a [u8]>, Vec<usize>);

    /// Gets the keys of the `page`.
    fn keys(page: &InnerPage) -> Vec<&[u8]> {
        page.keys().iter().map(Vec::as_slice).collect()
    }

    /// Gets the indexes of the children of the `page`.
    fn children(page: &InnerPage) -> Vec<usize> {
        page.children().iter().map(|id| id.index()).collect()
    }

    #[test]
    fn child_index() {
        let page: InnerPage = page(&[b"b", b"d"]);
        let test_cases: &[(&[u8], usize)] = &[
            (b"", 0),
            (b"a", 0),
            (b"b", 1),
            (b"c", 1),
            (b"d", 2),
            (b"e", 2),
        ];
        for (key, expected) in test_cases {
            assert_eq!(page.child_index(key), *expected, "key: {key:?}");
        }
    }

    #[test]
    fn separator() {
        let test_cases: &[(&[u8], &[u8], &[u8])] = &[
            (b"", b"a", b"a"),
            (b"a", b"b", b"b"),
            (b"apple", b"banana", b"b"),
            (b"abc", b"abd", b"abd"),
            (b"abc", b"abcd", b"abcd"),
            (b"ab", b"abcdef", b"abc"),
            (b"ab\xff", b"ac", b"ac"),
        ];
        for (left, right, expected) in test_cases {
            let separator: Vec<u8> = InnerPage::separator(left, right);
            assert_eq!(separator, *expected, "left: {left:?}, right: {right:?}");
        }
    }

    #[test]
    fn low_separator() {
        let test_cases: &[(&[u8], &[u8], &[u8])] = &[
            (b"", b"a", b"\0"),
            (b"a", b"b", b"b"),
            (b"apple", b"banana", b"b"),
            (b"apple", b"cherry", b"b"),
            (b"abc", b"abx", b"abd"),
            (b"abc", b"abcd", b"abc\0"),
            (b"ab", b"ab\0", b"ab\0"),
            (b"ab\xff", b"ac", b"ac"),
        ];
        for (left, right, expected) in test_cases {
            let separator: Vec<u8> = InnerPage::low_separator(left, right);
            assert_eq!(separator, *expected, "left: {left:?}, right: {right:?}");
            assert_eq!(
                separator.len(),
                InnerPage::separator(left, right).len(),
                "left: {left:?}, right: {right:?}"
            );
        }
    }

    #[test]
    fn insert_then_remove() {
        let mut page: InnerPage = page(&[b"b", b"f"]);
        let added: Vec<(Vec<u8>, PageId)> = vec![
            (b"c".to_vec(), PageId::new(7)),
            (b"d".to_vec(), PageId::new(8)),
        ];
        page.insert(1, added);
        assert_eq!(page.keys(), [b"b", b"c", b"d", b"f"]);
        assert_eq!(children(&page), [0, 1, 7, 8, 2]);
        assert_eq!(page.remove(1), (b"c".to_vec(), PageId::new(7)));
        assert_eq!(page.keys(), [b"b", b"d", b"f"]);
        assert_eq!(children(&page), [0, 1, 8, 2]);
    }

    #[test]
    fn encoded_len() {
        let page: InnerPage = page(&[b"b", b"def"]);
        let keys: usize = 2 * InnerPage::KEY_OVERHEAD + 4;
        assert_eq!(page.encoded_len(), Page::HEADER_LEN + 3 * 8 + keys);
        assert_eq!(page.child_lens(), [8, 17, 19]);
    }

    #[test]
    fn encode_then_decode() {
        let page: InnerPage = page(&[b"b", b"def"]);
        let blocks: [BlockId; 3] = [BlockId::new(4), BlockId::new(9), BlockId::new(2)];
        let mut buffer: Vec<u8> = Vec::default();
        page.encode(&blocks, &mut buffer);
        assert_eq!(buffer.len() + Page::HEADER_LEN, page.encoded_len());
        let mut rest: &[u8] = &buffer;
        let (decoded, children): (InnerPage, Vec<BlockId>) =
            InnerPage::decode(&mut rest, 1, 2, &[]).unwrap();
        assert_eq!((keys(&decoded), children), (keys(&page), blocks.to_vec()));
        assert!(decoded.children().is_empty() && rest.is_empty());
        for len in 0..buffer.len() {
            assert!(
                InnerPage::decode(&mut &buffer[..len], 1, 2, &[]).is_none(),
                "len: {len}"
            );
        }
    }

    #[test]
    fn decode_keys_out_of_order() {
        let mut buffer: Vec<u8> = Vec::default();
        let distinct: [BlockId; 3] = [BlockId::new(2), BlockId::new(3), BlockId::new(4)];
        page(&[b"b", b"def"]).encode(&distinct, &mut buffer);
        buffer[16] = b'x';
        assert!(InnerPage::decode(&mut &buffer[..], 1, 2, &[]).is_none());
        let mut header_child: Vec<u8> = Vec::default();
        page(&[b"b"]).encode(&[BlockId::new(1), BlockId::new(2)], &mut header_child);
        assert!(InnerPage::decode(&mut &header_child[..], 1, 1, &[]).is_none());
        let mut duplicate: Vec<u8> = Vec::default();
        page(&[b"b", b"def"]).encode(
            &[BlockId::new(2), BlockId::new(3), BlockId::new(2)],
            &mut duplicate,
        );
        assert!(InnerPage::decode(&mut &duplicate[..], 1, 2, &[]).is_none());
        let mut short: &[u8] = &buffer[..8];
        assert!(InnerPage::decode(&mut short, 1, u64::MAX, &[]).is_none());
    }

    #[test]
    fn split_then_merge() {
        let mut page: InnerPage = page(&[b"b", b"c", b"d", b"e", b"f"]);
        let pages: Vec<(Vec<u8>, InnerPage)> = page.split(&[2, 4]);
        assert_eq!(
            (keys(&page), children(&page)),
            (vec![b"b".as_slice()], vec![0, 1])
        );
        let split: Vec<Split> = pages
            .iter()
            .map(|(key, page)| (key.as_slice(), keys(page), children(page)))
            .collect();
        let expected: Vec<Split> = vec![
            (b"c", vec![b"d"], vec![2, 3]),
            (b"e", vec![b"f"], vec![4, 5]),
        ];
        assert_eq!(split, expected);
        for (key, right) in pages {
            page.merge(key, right);
        }
        assert_eq!(keys(&page), [b"b", b"c", b"d", b"e", b"f"]);
        assert_eq!(children(&page), [0, 1, 2, 3, 4, 5]);
    }
}

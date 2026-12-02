use crate::disk::{Page, PageId};

/// A page of a [Tree](crate::disk::Tree) that leads each key to one of its child pages.
///
/// # Note
/// - It has one more child than keys. A key is between the two children around it.
/// - Each key is above every key of the child before it, and at most each key of the child after.
#[derive(Clone, Debug)]
pub(crate) struct InnerPage {
    keys: Vec<Vec<u8>>,
    children: Vec<PageId>,
}

impl InnerPage {
    //! Constants

    /// The bytes of an encoded child.
    pub(crate) const CHILD_LEN: usize = 8;

    /// The bytes of an encoded key besides the key: its length.
    pub(crate) const KEY_OVERHEAD: usize = 4;
}

impl InnerPage {
    //! Construction

    /// Creates the [InnerPage] with only the `child`.
    pub(crate) fn new(child: PageId) -> Self {
        Self {
            keys: Vec::default(),
            children: vec![child],
        }
    }
}

impl InnerPage {
    //! Properties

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
        self.keys
            .partition_point(|separator| separator.as_slice() <= key)
    }

    /// Gets the length of the encoded page.
    pub(crate) fn encoded_len(&self) -> usize {
        let keys: usize = self
            .keys
            .iter()
            .map(|key| Self::KEY_OVERHEAD + key.len())
            .sum();
        Page::HEADER_LEN + Self::CHILD_LEN * self.children.len() + keys
    }

    /// Gets the length of each encoded child, with the key before it.
    pub(crate) fn child_lens(&self) -> Vec<usize> {
        let after = self
            .keys
            .iter()
            .map(|key| Self::KEY_OVERHEAD + key.len() + Self::CHILD_LEN);
        [Self::CHILD_LEN].into_iter().chain(after).collect()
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
        self.keys.splice(index..index, keys);
        self.children.splice(index + 1..index + 1, children);
    }

    /// Removes the child after the one at the `index`, and gives it with the key before it.
    ///
    /// # Panics
    /// - If there is no child after the `index`.
    pub(crate) fn remove(&mut self, index: usize) -> (Vec<u8>, PageId) {
        (self.keys.remove(index), self.children.remove(index + 1))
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
            pages.push((key, InnerPage { keys, children }));
        }
        pages.reverse();
        pages
    }

    /// Moves the children of the `right` page to the end of this one, with the `key` between.
    pub(crate) fn merge(&mut self, key: Vec<u8>, right: InnerPage) {
        self.keys.push(key);
        self.keys.extend(right.keys);
        self.children.extend(right.children);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes a page whose children have the ids from zero up, with the `keys` between them.
    fn page(keys: &[&[u8]]) -> InnerPage {
        let mut page: InnerPage = InnerPage::new(PageId::new(0));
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
        assert_eq!(page.child_lens(), [8, 13, 15]);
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

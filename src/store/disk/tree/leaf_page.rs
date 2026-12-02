use crate::disk::{InnerPage, LeafEntry, Page};

/// A page of a [Tree](crate::disk::Tree) that holds entries, in key order.
#[derive(Clone, Debug, Default)]
pub(crate) struct LeafPage {
    entries: Vec<LeafEntry>,
}

impl LeafPage {
    //! Properties

    /// Gets the entries.
    pub(crate) fn entries(&self) -> &[LeafEntry] {
        &self.entries
    }

    /// Gets the entry of the `key`.
    pub(crate) fn get(&self, key: &[u8]) -> Option<&LeafEntry> {
        let index: usize = self.search(key).ok()?;
        Some(&self.entries[index])
    }

    /// Gets the index of the entry of the `key`, or the index where it would go.
    fn search(&self, key: &[u8]) -> Result<usize, usize> {
        self.entries
            .binary_search_by(|entry| entry.key.as_slice().cmp(key))
    }

    /// Gets the length of the encoded page.
    pub(crate) fn encoded_len(&self) -> usize {
        let entries: usize = self.entries.iter().map(LeafEntry::encoded_len).sum();
        Page::HEADER_LEN + entries
    }

    /// Gets the length of each encoded entry.
    pub(crate) fn entry_lens(&self) -> Vec<usize> {
        self.entries.iter().map(LeafEntry::encoded_len).collect()
    }
}

impl LeafPage {
    //! Change

    /// Writes the `value` of the `key`, from the commit with the `version`. No value deletes it.
    ///
    /// # Note
    /// - It gives whether the page changed.
    pub(crate) fn write(&mut self, key: Vec<u8>, version: u64, value: Option<Vec<u8>>) -> bool {
        match (self.search(&key), value) {
            (Ok(index), Some(value)) => {
                self.entries[index] = LeafEntry {
                    key,
                    version,
                    value,
                }
            }
            (Err(index), Some(value)) => {
                let entry: LeafEntry = LeafEntry {
                    key,
                    version,
                    value,
                };
                self.entries.insert(index, entry);
            }
            (Ok(index), None) => {
                self.entries.remove(index);
            }
            (Err(_), None) => return false,
        }
        true
    }
}

impl LeafPage {
    //! Split & Merge

    /// Moves the entries from each of the `cuts` on to a new page, and gives the new pages.
    ///
    /// # Note
    /// - A cut is the index of the first entry of a new page. The cuts rise.
    /// - Each new page comes with the key that its parent leads to it with.
    ///
    /// # Panics
    /// - If a cut is zero or past the last entry, or the cuts don't rise.
    pub(crate) fn split(&mut self, cuts: &[usize]) -> Vec<(Vec<u8>, LeafPage)> {
        let mut pages: Vec<(Vec<u8>, LeafPage)> = Vec::default();
        for cut in cuts.iter().rev() {
            debug_assert!(*cut > 0 && *cut < self.entries.len());

            let entries: Vec<LeafEntry> = self.entries.split_off(*cut);
            let key: Vec<u8> = InnerPage::separator(&self.entries[cut - 1].key, &entries[0].key);
            pages.push((key, LeafPage { entries }));
        }
        pages.reverse();
        pages
    }

    /// Moves the entries of the `right` page to the end of this one.
    ///
    /// # Panics
    /// - If a key of the `right` page isn't above every key of this one.
    pub(crate) fn merge(&mut self, right: LeafPage) {
        debug_assert!(match (self.entries.last(), right.entries.first()) {
            (Some(last), Some(first)) => last.key < first.key,
            _ => true,
        });

        self.entries.extend(right.entries);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes a page with an entry of each of the `keys`, whose value is the key.
    fn page(keys: &[&[u8]]) -> LeafPage {
        let mut page: LeafPage = LeafPage::default();
        for key in keys {
            assert!(page.write(key.to_vec(), 1, Some(key.to_vec())));
        }
        page
    }

    /// Gets the keys of the `page`.
    fn keys(page: &LeafPage) -> Vec<&[u8]> {
        page.entries()
            .iter()
            .map(|entry| entry.key.as_slice())
            .collect()
    }

    #[test]
    fn write_keeps_keys_in_order() {
        let mut page: LeafPage = page(&[b"c", b"a", b"b"]);
        assert_eq!(keys(&page), [b"a", b"b", b"c"]);
        assert!(page.write(b"b".to_vec(), 2, Some(b"2".to_vec())));
        let entry: &LeafEntry = page.get(b"b").unwrap();
        assert_eq!(
            (entry.version, entry.value.as_slice()),
            (2, b"2".as_slice())
        );
        assert!(page.write(b"a".to_vec(), 3, None));
        assert!(!page.write(b"d".to_vec(), 3, None));
        assert_eq!(keys(&page), [b"b", b"c"]);
        assert_eq!(page.get(b"a"), None);
    }

    #[test]
    fn encoded_len() {
        let page: LeafPage = page(&[b"a", b"bcd"]);
        let entries: usize = 2 * LeafEntry::OVERHEAD + 2 * (1 + 3);
        assert_eq!(page.encoded_len(), Page::HEADER_LEN + entries);
        assert_eq!(page.entry_lens(), [18, 22]);
    }

    #[test]
    fn split_then_merge() {
        let mut page: LeafPage = page(&[b"aa", b"ab", b"ba", b"bb", b"ca"]);
        let pages: Vec<(Vec<u8>, LeafPage)> = page.split(&[2, 4]);
        assert_eq!(keys(&page), [b"aa", b"ab"]);
        let split: Vec<(&[u8], Vec<&[u8]>)> = pages
            .iter()
            .map(|(key, page)| (key.as_slice(), keys(page)))
            .collect();
        let expected: Vec<(&[u8], Vec<&[u8]>)> =
            vec![(b"b", vec![b"ba", b"bb"]), (b"c", vec![b"ca"])];
        assert_eq!(split, expected);
        for (_, right) in pages {
            page.merge(right);
        }
        assert_eq!(keys(&page), [b"aa", b"ab", b"ba", b"bb", b"ca"]);
    }
}

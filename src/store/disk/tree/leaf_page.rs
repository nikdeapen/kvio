use crate::disk::{BlockId, InnerPage, KeyHints, LeafEntry, NewRun, Page, ValueRun};
use std::ops::Bound;

/// A page of a [Tree](crate::disk::Tree) that holds entries, in key order.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub(crate) struct LeafPage {
    entries: Vec<LeafEntry>,
    hints: KeyHints,
    entries_encoded_len: usize,
    large_len: usize,
}

impl LeafPage {
    /// Creates a leaf page from `entries` and computes its cached lengths.
    fn from_entries(entries: Vec<LeafEntry>) -> Self {
        let mut page: Self = Self {
            entries,
            hints: KeyHints::default(),
            entries_encoded_len: 0,
            large_len: 0,
        };
        page.recount();
        page
    }

    /// Gets the key of the `entry`.
    fn key_of(entry: &LeafEntry) -> &[u8] {
        &entry.key
    }

    /// Recomputes the key hints, and the cached encoded and large-value byte lengths.
    fn recount(&mut self) {
        self.hints = KeyHints::of(&self.entries, Self::key_of);
        let mut encoded: usize = 0;
        let mut large: usize = 0;
        for entry in &self.entries {
            encoded += entry.encoded_len();
            large += entry.large_len();
        }
        self.entries_encoded_len = encoded;
        self.large_len = large;
    }
}

impl LeafPage {
    //! Constants

    /// The part of the entries beside a key written in order that can be newer: one of this many.
    ///
    /// # Note
    /// - A key written before can be written again while keys are written in order.
    /// - A smaller part splits the leaves of such keys in half when more of them are written again.
    /// - A larger part takes more keys that were written in no order for keys written in order.
    const NEWER_PART: usize = 8;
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
        self.hints.search(&self.entries, Self::key_of, key)
    }

    /// Gets the index of the entry of the `key`, if the key was written in key order.
    ///
    /// # Note
    /// - It was if each entry after it is from an earlier commit than the entry before it.
    /// - And if few entries before that one are from a later commit than that one.
    /// - So the last entry can be, and the first one wasn't.
    pub(crate) fn ordered_index(&self, key: &[u8]) -> Option<usize> {
        let index: usize = self.search(key).ok()?;
        let (before, after): (&[LeafEntry], &[LeafEntry]) = self.entries.split_at(index);
        let last: Option<u64> = before.last()?.newest();
        let is_below: bool = after[1..].iter().all(|entry| entry.newest() < last);
        (is_below && self.is_newer_than_most(before, last)).then_some(index)
    }

    /// Gets the index of the entry of the `key`, if the key was written in reverse key order.
    ///
    /// # Note
    /// - It was if the entry after it is from a later commit than each entry before it.
    /// - And if few entries after that one are from a later commit than that one.
    /// - So the first entry can be, and the last one wasn't.
    pub(crate) fn reverse_index(&self, key: &[u8]) -> Option<usize> {
        let index: usize = self.search(key).ok()?;
        let (before, after): (&[LeafEntry], &[LeafEntry]) = self.entries.split_at(index);
        let next: Option<u64> = after.get(1)?.newest();
        let is_above: bool = before.iter().all(|entry| entry.newest() < next);
        (is_above && self.is_newer_than_most(&after[1..], next)).then_some(index)
    }

    /// Checks whether few of the `entries` are from a later commit than the `version`.
    ///
    /// # Note
    /// - One of them can be, and so can a part of them. See [LeafPage::NEWER_PART].
    fn is_newer_than_most(&self, entries: &[LeafEntry], version: Option<u64>) -> bool {
        let newer = entries.iter().filter(|entry| entry.newest() > version);
        newer.count() <= (entries.len() / Self::NEWER_PART).max(1)
    }

    /// Gets the length of the start that the keys share.
    pub(crate) fn prefix_len(&self) -> usize {
        self.hints.prefix_len()
    }

    /// Gets the start that the keys share.
    pub(crate) fn prefix(&self) -> &[u8] {
        self.entries
            .first()
            .map_or(&[], |first| &first.key[..self.prefix_len()])
    }

    /// Gets the length of the encoded page.
    pub(crate) fn encoded_len(&self) -> usize {
        let (entries, prefix): (usize, usize) = (self.entries.len(), self.prefix_len());
        Page::HEADER_LEN + Page::truncated_len(self.entries_encoded_len, entries, prefix)
    }

    /// Gets the number of bytes that the page counts for in memory.
    ///
    /// # Note
    /// - It's the encoded length, and the bytes of the large values in memory.
    pub(crate) fn memory_len(&self) -> usize {
        self.encoded_len() + self.large_len
    }

    /// Gets the length of each encoded entry, without the prefix.
    pub(crate) fn entry_lens(&self) -> Vec<usize> {
        let prefix: usize = self.prefix_len();
        let lens = self.entries.iter().map(LeafEntry::encoded_len);
        lens.map(|len| len - prefix).collect()
    }

    /// Gets the length of the encoded page that a merge of the `right` page would make.
    pub(crate) fn merged_len(&self, right: &LeafPage) -> usize {
        let first: Option<&LeafEntry> = self.entries.first().or(right.entries.first());
        let last: Option<&LeafEntry> = right.entries.last().or(self.entries.last());
        let prefix: usize = match (first, last) {
            (Some(first), Some(last)) => Page::common_len(&first.key, &last.key),
            _ => 0,
        };
        let full: usize = self.entries_encoded_len + right.entries_encoded_len;
        let entries: usize = self.entries.len() + right.entries.len();
        Page::HEADER_LEN + Page::truncated_len(full, entries, prefix)
    }

    /// Gets the runs of the large values that a checkpoint wrote.
    pub(crate) fn runs(&self) -> impl Iterator<Item = ValueRun> {
        self.entries.iter().flat_map(LeafEntry::runs)
    }

    /// Gets the newest commit version across all entries.
    pub(crate) fn max_version(&self) -> Option<u64> {
        self.entries.iter().filter_map(LeafEntry::newest).max()
    }

    /// Gets the number of bytes of the values in memory.
    #[cfg(test)]
    pub(crate) fn bytes_len(&self) -> usize {
        self.entries.iter().map(LeafEntry::bytes_len).sum()
    }
}

impl LeafPage {
    //! Change

    /// Writes the `value` of the `key`, from the commit with the `version`. No value deletes it.
    ///
    /// # Note
    /// - The versions of the key that no read from the `horizon` on can see are dropped.
    /// - The blocks of the runs of the dropped versions go to the `retired` blocks.
    /// - It gives whether the page changed.
    #[cfg(test)]
    pub(crate) fn write(
        &mut self,
        key: &[u8],
        version: u64,
        value: Option<Vec<u8>>,
        horizon: u64,
        retired: &mut Vec<BlockId>,
    ) -> bool {
        self.write_tracked(key, version, value, horizon, retired)
            .is_some()
    }

    /// Writes `value` to `key` in one lookup, returning `(is_added, stale_version)` if changed.
    pub(crate) fn write_tracked(
        &mut self,
        key: &[u8],
        version: u64,
        value: Option<Vec<u8>>,
        horizon: u64,
        retired: &mut Vec<BlockId>,
    ) -> Option<(bool, Option<u64>)> {
        match (self.search(key), value) {
            (Ok(index), value) => {
                let entry: &mut LeafEntry = &mut self.entries[index];
                self.entries_encoded_len -= entry.encoded_len();
                self.large_len -= entry.large_len();
                entry.write(version, value, horizon, retired);
                if entry.is_empty() {
                    self.entries.remove(index);
                    self.hints.remove(&self.entries, index, Self::key_of);
                    Some((false, None))
                } else {
                    self.entries_encoded_len += entry.encoded_len();
                    self.large_len += entry.large_len();
                    Some((false, entry.stale_version()))
                }
            }
            (Err(index), Some(value)) => {
                let entry: LeafEntry = LeafEntry::new(key.to_vec(), version, value);
                self.entries_encoded_len += entry.encoded_len();
                self.large_len += entry.large_len();
                self.entries.insert(index, entry);
                self.hints.insert(&self.entries, index, Self::key_of);
                Some((true, None))
            }
            (Err(_), None) => None,
        }
    }

    /// Deletes the live entries between the `start` and the `end`, at the `version`.
    ///
    /// # Note
    /// - The versions that no read from the `horizon` on can see are dropped.
    /// - The blocks of the dropped runs go to the `retired` blocks.
    /// - Keys that still have stale versions go to `stale` with their prune horizon.
    /// - It gives a key that belonged to this leaf if the page changed, for balancing.
    pub(crate) fn delete_range(
        &mut self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        version: u64,
        horizon: u64,
        retired: &mut Vec<BlockId>,
        stale: &mut Vec<(u64, Vec<u8>)>,
    ) -> Option<Vec<u8>> {
        let first: usize = match start {
            Bound::Unbounded => 0,
            Bound::Included(key) => self
                .entries
                .partition_point(|entry| entry.key.as_slice() < key),
            Bound::Excluded(key) => self
                .entries
                .partition_point(|entry| entry.key.as_slice() <= key),
        };
        let last: usize = match end {
            Bound::Unbounded => self.entries.len(),
            Bound::Included(key) => self
                .entries
                .partition_point(|entry| entry.key.as_slice() <= key),
            Bound::Excluded(key) => self
                .entries
                .partition_point(|entry| entry.key.as_slice() < key),
        };
        if first >= last {
            return None;
        }
        let mut changed: Option<Vec<u8>> = None;
        let mut write: usize = first;
        for read in first..last {
            let entry: &mut LeafEntry = &mut self.entries[read];
            if entry.at(version).is_some() {
                if changed.is_none() {
                    changed = Some(entry.key.clone());
                }
                entry.write(version, None, horizon, retired);
                if let Some(prune_at) = entry.stale_version() {
                    stale.push((prune_at, entry.key.clone()));
                }
            }
            if !self.entries[read].is_empty() {
                if write != read {
                    self.entries.swap(write, read);
                }
                write += 1;
            }
        }
        if write < last {
            self.entries.drain(write..last);
        }
        if changed.is_some() {
            self.recount();
        }
        changed
    }

    /// Drops the versions of the `key` that no read from the `horizon` on can see.
    ///
    /// # Note
    /// - The blocks of the runs of the dropped versions go to the `retired` blocks.
    /// - It gives whether the page changed.
    pub(crate) fn prune(&mut self, key: &[u8], horizon: u64, retired: &mut Vec<BlockId>) -> bool {
        let Ok(index) = self.search(key) else {
            return false;
        };
        let entry: &mut LeafEntry = &mut self.entries[index];
        self.entries_encoded_len -= entry.encoded_len();
        self.large_len -= entry.large_len();
        let is_pruned: bool = entry.prune(horizon, retired);
        if entry.is_empty() {
            self.entries.remove(index);
            self.hints.remove(&self.entries, index, Self::key_of);
        } else {
            self.entries_encoded_len += entry.encoded_len();
            self.large_len += entry.large_len();
        }
        is_pruned
    }

    /// Gives the large value of the `key` and `version` the `run` that a checkpoint wrote it to.
    ///
    /// # Note
    /// - It gives whether the page still has the value.
    pub(crate) fn save_run(&mut self, key: &[u8], version: u64, run: ValueRun) -> bool {
        let Ok(index) = self.search(key) else {
            return false;
        };
        let entry: &mut LeafEntry = &mut self.entries[index];
        self.entries_encoded_len -= entry.encoded_len();
        self.large_len -= entry.large_len();
        let saved: bool = entry.save_run(version, run);
        self.entries_encoded_len += entry.encoded_len();
        self.large_len += entry.large_len();
        saved
    }

    /// Collects stored large value runs whose first block is at or above `min_block`.
    pub(crate) fn stored_runs_from(&self, min_block: u64, out: &mut Vec<(Vec<u8>, u64, ValueRun)>) {
        for entry in &self.entries {
            entry.stored_runs_from(min_block, out);
        }
    }

    /// Replaces a stored `old` run of `key` at `version` with `new`.
    pub(crate) fn replace_run(
        &mut self,
        key: &[u8],
        version: u64,
        old: ValueRun,
        new: ValueRun,
    ) -> bool {
        let Ok(index) = self.search(key) else {
            return false;
        };
        self.entries[index].replace_run(version, old, new)
    }
}

impl LeafPage {
    //! Split & Merge

    /// Moves the entries from each of the `cuts` on to a new page, and gives the new pages.
    ///
    /// # Note
    /// - A cut is the index of the first entry of a new page. The cuts rise.
    /// - Each new page comes with the key that its parent leads to it with.
    /// - The `added` key is of the entry that a write just added, if one did.
    /// - A new page that starts with an added entry written in reverse key order has a low key.
    /// - So the keys written next, which come right before the entry, go to that page.
    ///
    /// # Panics
    /// - If a cut is zero or past the last entry, or the cuts don't rise.
    pub(crate) fn split(
        &mut self,
        cuts: &[usize],
        added: Option<&[u8]>,
    ) -> Vec<(Vec<u8>, LeafPage)> {
        let reverse: Option<usize> = added.and_then(|key| self.reverse_index(key));
        let mut pages: Vec<(Vec<u8>, LeafPage)> = Vec::default();
        for cut in cuts.iter().rev() {
            debug_assert!(*cut > 0 && *cut < self.entries.len());

            let entries: Vec<LeafEntry> = self.entries.split_off(*cut);
            let (left, right): (&[u8], &[u8]) = (&self.entries[cut - 1].key, &entries[0].key);
            let key: Vec<u8> = match reverse == Some(*cut) {
                true => InnerPage::low_separator(left, right),
                false => InnerPage::separator(left, right),
            };
            pages.push((key, LeafPage::from_entries(entries)));
        }
        self.recount();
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

        self.entries_encoded_len += right.entries_encoded_len;
        self.large_len += right.large_len;
        self.entries.extend(right.entries);
        self.hints = KeyHints::of(&self.entries, Self::key_of);
    }
}

impl LeafPage {
    //! Encoding

    /// Appends the encoded entries to the `buffer`, each key without the prefix.
    ///
    /// # Note
    /// - The page's header and prefix come before them. See [Page::encode].
    /// - A large value without a run gets one from the `new_run`.
    pub(crate) fn encode(&self, buffer: &mut Vec<u8>, new_run: &mut NewRun<'_>) {
        let prefix: usize = self.prefix_len();
        for entry in &self.entries {
            entry.encode(prefix, buffer, new_run);
        }
    }

    /// Takes the `count` encoded entries of a page from the front of the `bytes`.
    ///
    /// # Note
    /// - Each key starts with the `prefix`.
    /// - It gives `None` if the bytes don't start with whole entries whose keys rise.
    pub(crate) fn decode(bytes: &mut &[u8], count: u64, prefix: &[u8]) -> Option<Self> {
        if count > (bytes.len() / LeafEntry::MIN_ENCODED_LEN) as u64 {
            return None;
        }
        let mut entries: Vec<LeafEntry> = Vec::with_capacity(count as usize);
        for _ in 0..count {
            entries.push(LeafEntry::decode(bytes, prefix)?);
        }
        let is_sorted: bool = entries.is_sorted_by(|left, right| left.key < right.key);
        is_sorted.then(|| Self::from_entries(entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IndexValue;

    /// Makes a page with an entry of each of the `keys`, whose value is the key.
    fn page(keys: &[&[u8]]) -> LeafPage {
        let mut page: LeafPage = LeafPage::default();
        for key in keys {
            assert!(page.write(key, 1, Some(key.to_vec()), 1, &mut Vec::default()));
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
        assert!(page.write(b"b", 2, Some(b"2".to_vec()), 2, &mut Vec::default()));
        let found: Option<(u64, IndexValue<ValueRun>)> = page
            .get(b"b")
            .and_then(|entry| entry.at(2))
            .map(|at| (at.version, at.value));
        assert_eq!(found, Some((2, IndexValue::Bytes(b"2".as_slice()))));
        assert!(page.write(b"a", 3, None, 3, &mut Vec::default()));
        assert!(!page.write(b"d", 3, None, 3, &mut Vec::default()));
        assert_eq!(keys(&page), [b"b", b"c"]);
        assert_eq!(page.get(b"a"), None);
    }

    #[test]
    fn deletes_wait_for_the_horizon() {
        let mut page: LeafPage = page(&[b"a", b"b"]);
        assert!(page.write(b"a", 2, None, 1, &mut Vec::default()));
        assert!(page.write(b"b", 2, Some(b"2".to_vec()), 1, &mut Vec::default()));
        assert_eq!(keys(&page), [b"a", b"b"]);
        assert!(!page.prune(b"a", 1, &mut Vec::default()));
        assert!(page.prune(b"a", 2, &mut Vec::default()));
        assert!(page.prune(b"b", 2, &mut Vec::default()));
        assert!(!page.prune(b"c", 2, &mut Vec::default()));
        assert_eq!(keys(&page), [b"b"]);
        assert_eq!(page.get(b"b").map(LeafEntry::len), Some(1));
    }

    #[test]
    fn ordered_index() {
        let mut page: LeafPage = LeafPage::default();
        let written: [(&[u8], u64); 6] = [
            (b"a", 5),
            (b"b", 2),
            (b"c", 4),
            (b"d", 4),
            (b"e", 4),
            (b"f", 1),
        ];
        for (key, version) in written {
            assert!(page.write(key, version, Some(key.to_vec()), 0, &mut Vec::default()));
        }
        let test_cases: &[(&[u8], Option<usize>)] = &[
            (b"a", None),
            (b"b", Some(1)),
            (b"c", None),
            (b"d", None),
            (b"e", Some(4)),
            (b"f", Some(5)),
            (b"g", None),
        ];
        for (key, expected) in test_cases {
            assert_eq!(page.ordered_index(key), *expected, "key: {key:?}");
        }
        assert!(page.write(b"b", 6, Some(b"b".to_vec()), 0, &mut Vec::default()));
        let test_cases: &[(&[u8], Option<usize>)] =
            &[(b"b", Some(1)), (b"c", Some(2)), (b"e", None), (b"f", None)];
        for (key, expected) in test_cases {
            assert_eq!(
                page.ordered_index(key),
                *expected,
                "with b written again, key: {key:?}"
            );
        }
    }

    #[test]
    fn reverse_index() {
        let mut page: LeafPage = LeafPage::default();
        let written: [(&[u8], u64); 9] = [
            (b"a", 1),
            (b"b", 4),
            (b"c", 2),
            (b"d", 5),
            (b"dd", 2),
            (b"e", 5),
            (b"f", 3),
            (b"g", 6),
            (b"h", 7),
        ];
        for (key, version) in written {
            assert!(page.write(key, version, Some(key.to_vec()), 0, &mut Vec::default()));
        }
        let test_cases: &[(&[u8], Option<usize>)] = &[
            (b"a", None),
            (b"b", None),
            (b"c", None),
            (b"d", None),
            (b"dd", None),
            (b"e", None),
            (b"f", Some(6)),
            (b"g", Some(7)),
            (b"h", None),
            (b"i", None),
        ];
        for (key, expected) in test_cases {
            assert_eq!(page.reverse_index(key), *expected, "key: {key:?}");
        }
        assert!(page.write(b"h", 8, None, 8, &mut Vec::default()));
        let test_cases: &[(&[u8], Option<usize>)] = &[
            (b"a", None),
            (b"c", Some(2)),
            (b"dd", None),
            (b"f", Some(6)),
            (b"g", None),
        ];
        for (key, expected) in test_cases {
            assert_eq!(
                page.reverse_index(key),
                *expected,
                "without h, key: {key:?}"
            );
        }
    }

    /// Makes a page of the keys from the `first` on with the `versions`, in key order.
    fn page_of(first: u8, versions: impl Iterator<Item = u64>) -> LeafPage {
        let mut page: LeafPage = LeafPage::default();
        for (key, version) in (first..).zip(versions) {
            assert!(page.write(&[key], version, Some(vec![key]), 0, &mut Vec::default()));
        }
        page
    }

    #[test]
    fn a_part_of_the_entries_beside_a_key_written_in_order_can_be_newer() {
        let part: usize = LeafPage::NEWER_PART;
        let test_cases: [(usize, usize, bool); 7] = [
            (1, 0, true),
            (3, 1, true),
            (3, 2, false),
            (2 * part - 1, 2, false),
            (2 * part, 2, true),
            (2 * part, 3, false),
            (3 * part, 3, true),
        ];
        for (count, newer, expected) in test_cases {
            let versions = (0..count).map(|index| if index < newer { 20 } else { 10 });
            let mut page: LeafPage = page_of(0, versions);
            let key: [u8; 1] = [count as u8];
            assert!(page.write(&key, 30, Some(key.to_vec()), 0, &mut Vec::default()));
            let found: Option<usize> = page.ordered_index(&key);
            assert_eq!(found.is_some(), expected, "key order: {count}, {newer}");
            let versions = (0..count).map(|index| if index < count - newer { 10 } else { 20 });
            let mut page: LeafPage = page_of(1, versions);
            assert!(page.write(&[0], 30, Some(vec![0]), 0, &mut Vec::default()));
            let found: Option<usize> = page.reverse_index(&[0]);
            assert_eq!(found.is_some(), expected, "reverse order: {count}, {newer}");
        }
    }

    #[test]
    fn encoded_len() {
        let page: LeafPage = page(&[b"a", b"bcd"]);
        let entry: usize =
            LeafEntry::OVERHEAD + LeafEntry::VERSION_OVERHEAD + LeafEntry::VALUE_OVERHEAD;
        assert_eq!(
            page.encoded_len(),
            Page::HEADER_LEN + 2 * entry + 2 * (1 + 3)
        );
        assert_eq!(page.entry_lens(), [entry + 2, entry + 6]);
    }

    #[test]
    fn split_then_merge() {
        let mut page: LeafPage = page(&[b"aa", b"ab", b"ba", b"bb", b"ca"]);
        let pages: Vec<(Vec<u8>, LeafPage)> = page.split(&[2, 4], None);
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
    #[test]
    fn split_at_a_key_written_in_reverse_order() {
        let written: [(&[u8], u64); 4] = [(b"aa", 1), (b"ae", 1), (b"ah", 2), (b"ag", 3)];
        let test_cases: &[(usize, &[u8], &[u8])] =
            &[(2, b"ag", b"af"), (2, b"ah", b"ag"), (3, b"ag", b"ah")];
        for (cut, added, expected) in test_cases {
            let mut page: LeafPage = LeafPage::default();
            for (key, version) in written {
                assert!(page.write(key, version, Some(key.to_vec()), 0, &mut Vec::default()));
            }
            let pages: Vec<(Vec<u8>, LeafPage)> = page.split(&[*cut], Some(added));
            assert_eq!(pages[0].0, *expected, "cut: {cut}, added: {added:?}");
        }
    }

    #[test]
    fn decode_rejects_excessive_entry_count() {
        let mut bytes: &[u8] = &[0; 64];
        assert_eq!(LeafPage::decode(&mut bytes, u64::MAX, &[]), None);
        assert_eq!(LeafPage::decode(&mut bytes, 3, &[]), None);
    }
}

use crate::disk::PageId;
use std::iter;

/// A set of pages of a [PageTable](crate::disk::PageTable), by id.
///
/// # Note
/// - It has a bit for each id, in words. A second row has a bit for each word with a page.
/// - So the pages of a set with few of them are found without a look at each id.
#[derive(Debug, Default)]
pub(crate) struct PageSet {
    words: Vec<u64>,

    /// A bit for each of the words, which is set if the word has a page.
    groups: Vec<u64>,
}

impl PageSet {
    //! Constants

    /// The number of bits in a word.
    const BITS: usize = u64::BITS as usize;
}

impl PageSet {
    //! Change

    /// Adds the page with the `id` if it's a `member`, and removes it if it isn't.
    pub(crate) fn set(&mut self, id: PageId, member: bool) {
        let word: usize = id.index() / Self::BITS;
        if word >= self.words.len() && member {
            self.words.resize(word + 1, 0);
            self.groups.resize(word / Self::BITS + 1, 0);
        }
        if let Some(bits) = self.words.get_mut(word) {
            Self::set_bit(bits, id.index() % Self::BITS, member);
            let has_page: bool = *bits != 0;
            Self::set_bit(
                &mut self.groups[word / Self::BITS],
                word % Self::BITS,
                has_page,
            );
        }
    }

    /// Sets the bit at the `index` of the `word` if it's to be `on`, and clears it if it isn't.
    fn set_bit(word: &mut u64, index: usize, on: bool) {
        if on {
            *word |= 1 << index;
        } else {
            *word &= !(1 << index);
        }
    }
}

impl PageSet {
    //! Properties

    /// Gets the ids of the pages, in order.
    pub(crate) fn ids(&self) -> impl Iterator<Item = PageId> + '_ {
        self.ids_from(0)
    }

    /// Gets the ids of the pages in order from the `start` index on, then the ones before it.
    pub(crate) fn ids_around(&self, start: usize) -> impl Iterator<Item = PageId> + '_ {
        let before = self.ids().take_while(move |id| id.index() < start);
        self.ids_from(start).chain(before)
    }

    /// Gets the ids of the pages from the `start` index on, in order.
    fn ids_from(&self, start: usize) -> impl Iterator<Item = PageId> + '_ {
        let first: usize = start / Self::BITS;
        Self::bits_from(&self.groups, first).flat_map(move |word| {
            let from: usize = if word == first { start % Self::BITS } else { 0 };
            let bits = Self::bits_from(&self.words[word..word + 1], from);
            bits.map(move |bit| PageId::new(word * Self::BITS + bit))
        })
    }

    /// Gets the indexes of the bits that are set in the `words`, from the `start` index on.
    fn bits_from(words: &[u64], start: usize) -> impl Iterator<Item = usize> + '_ {
        let first: usize = start / Self::BITS;
        let words = words.iter().enumerate().skip(first);
        words.flat_map(move |(index, word)| {
            let below: u64 = if index == first {
                (1 << (start % Self::BITS)) - 1
            } else {
                0
            };
            let mut left: u64 = *word & !below;
            iter::from_fn(move || {
                (left != 0).then(|| {
                    let bit: usize = left.trailing_zeros() as usize;
                    left &= left - 1;
                    index * Self::BITS + bit
                })
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A change of a set: the index of a page, and whether the page is a member then.
    type Change = (usize, bool);

    /// Gets the indexes of the pages of the `set`.
    fn indexes(set: &PageSet) -> Vec<usize> {
        set.ids().map(PageId::index).collect()
    }

    /// Counts the words of the `set` that are marked as words with a page.
    fn marked_words(set: &PageSet) -> u32 {
        set.groups.iter().map(|group| group.count_ones()).sum()
    }

    #[test]
    fn set() {
        let test_cases: &[(&[Change], &[usize])] = &[
            (&[], &[]),
            (&[(0, true)], &[0]),
            (&[(5, false)], &[]),
            (&[(300_000, false)], &[]),
            (&[(5, true), (5, true)], &[5]),
            (&[(5, true), (5, false)], &[]),
            (&[(5, true), (5, false), (5, false)], &[]),
            (&[(9, true), (3, true), (64, true)], &[3, 9, 64]),
            (&[(63, true), (64, true), (63, false)], &[64]),
            (&[(64, true), (65, true), (64, false)], &[65]),
            (
                &[(4095, true), (4096, true), (0, true), (300_000, true)],
                &[0, 4095, 4096, 300_000],
            ),
            (
                &[(4096, true), (300_000, true), (4096, false), (7, true)],
                &[7, 300_000],
            ),
            (&[(300_000, true), (300_000, false), (1, true)], &[1]),
        ];
        for (changes, expected) in test_cases {
            let mut set: PageSet = PageSet::default();
            for (index, member) in *changes {
                set.set(PageId::new(*index), *member);
            }
            assert_eq!(indexes(&set), *expected, "changes: {changes:?}");
        }
    }

    #[test]
    fn ids_around() {
        let pages: [usize; 7] = [0, 5, 63, 64, 200, 4096, 300_000];
        let mut set: PageSet = PageSet::default();
        for index in pages {
            set.set(PageId::new(index), true);
        }
        let test_cases: &[(usize, usize)] = &[
            (0, 0),
            (1, 1),
            (5, 1),
            (6, 2),
            (63, 2),
            (64, 3),
            (65, 4),
            (200, 4),
            (201, 5),
            (4095, 5),
            (4096, 5),
            (4097, 6),
            (262_144, 6),
            (300_000, 6),
            (300_001, 0),
            (9_000_000, 0),
        ];
        for (start, first) in test_cases {
            let around = set.ids_around(*start).map(PageId::index);
            let expected = pages[*first..].iter().chain(&pages[..*first]).copied();
            assert_eq!(
                around.collect::<Vec<usize>>(),
                expected.collect::<Vec<usize>>(),
                "start: {start}"
            );
        }
        assert_eq!(PageSet::default().ids_around(7).count(), 0);
    }

    #[test]
    fn a_word_without_pages_is_passed_over() {
        let mut set: PageSet = PageSet::default();
        for index in [1, 70, 5000, 300_000] {
            set.set(PageId::new(index), true);
        }
        assert_eq!(marked_words(&set), 4);
        for index in [70, 300_000] {
            set.set(PageId::new(index), false);
        }
        assert_eq!(marked_words(&set), 2);
        assert_eq!(indexes(&set), [1, 5000]);
    }

    #[test]
    fn every_bit_of_a_word_is_a_page() {
        let mut set: PageSet = PageSet::default();
        let all: Vec<usize> = (0..200).collect();
        for index in &all {
            set.set(PageId::new(*index), true);
        }
        assert_eq!(indexes(&set), all);
        assert_eq!(set.words[..3], [u64::MAX; 3]);
    }
}

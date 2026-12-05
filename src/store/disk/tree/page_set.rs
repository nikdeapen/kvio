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
        Self::bits(&self.groups).flat_map(|word| {
            let bits = Self::bits(&self.words[word..word + 1]);
            bits.map(move |bit| PageId::new(word * Self::BITS + bit))
        })
    }

    /// Gets the indexes of the bits that are set in the `words`, in order.
    fn bits(words: &[u64]) -> impl Iterator<Item = usize> + '_ {
        words.iter().enumerate().flat_map(|(index, word)| {
            let mut left: u64 = *word;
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

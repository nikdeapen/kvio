use crate::disk::Page;
use std::cmp::Ordering;

/// The first bytes of each key of a page after the prefix the keys share, for a fast search.
///
/// # Note
/// - A search compares the hints first, and only the keys of equal hints.
/// - Keys of unequal hints are in the order of their hints.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub(crate) struct KeyHints {
    prefix_len: usize,
    hints: Vec<u32>,
}

impl KeyHints {
    //! Construction

    /// Creates the hints of the `len` keys of a page, from the key at each index.
    pub(crate) fn of<'a>(len: usize, key_at: impl Fn(usize) -> &'a [u8]) -> Self {
        let prefix_len: usize = Self::prefix_len_of(len, &key_at);
        let hints = (0..len).map(|index| Self::hint(&key_at(index)[prefix_len..]));
        Self {
            prefix_len,
            hints: hints.collect(),
        }
    }

    /// Gets the length of the start that the first and last of the `len` keys share.
    fn prefix_len_of<'a>(len: usize, key_at: impl Fn(usize) -> &'a [u8]) -> usize {
        match len {
            0 => 0,
            _ => Page::common_len(key_at(0), key_at(len - 1)),
        }
    }

    /// Gets the hint of the `suffix` of a key, with zeros past its end.
    fn hint(suffix: &[u8]) -> u32 {
        let mut bytes: [u8; 4] = [0; 4];
        let len: usize = suffix.len().min(4);
        bytes[..len].copy_from_slice(&suffix[..len]);
        u32::from_be_bytes(bytes)
    }
}

impl KeyHints {
    //! Properties

    /// Gets the length of the start that the keys share.
    pub(crate) fn prefix_len(&self) -> usize {
        self.prefix_len
    }
}

impl KeyHints {
    //! Changes

    /// Adds the hint of the key at the `index`, which was just inserted to make `len` keys.
    pub(crate) fn insert<'a>(
        &mut self,
        len: usize,
        index: usize,
        key_at: impl Fn(usize) -> &'a [u8],
    ) {
        match Self::prefix_len_of(len, &key_at) == self.prefix_len {
            true => {
                let hint: u32 = Self::hint(&key_at(index)[self.prefix_len..]);
                self.hints.insert(index, hint);
            }
            false => *self = Self::of(len, key_at),
        }
    }

    /// Removes the hint at the `index`, whose key was just removed to leave `len` keys.
    pub(crate) fn remove<'a>(
        &mut self,
        len: usize,
        index: usize,
        key_at: impl Fn(usize) -> &'a [u8],
    ) {
        match Self::prefix_len_of(len, &key_at) == self.prefix_len {
            true => _ = self.hints.remove(index),
            false => *self = Self::of(len, key_at),
        }
    }
}

impl KeyHints {
    //! Search

    /// Gets the index of the `key` among the `len` keys, or the index where it would go.
    ///
    /// # Note
    /// - The hints must be of the keys, which rise.
    pub(crate) fn search<'a>(
        &self,
        len: usize,
        key_at: impl Fn(usize) -> &'a [u8],
        key: &[u8],
    ) -> Result<usize, usize> {
        debug_assert_eq!(self, &Self::of(len, &key_at));

        if len == 0 {
            return Err(0);
        }
        let prefix: &[u8] = &key_at(0)[..self.prefix_len];
        let Some((head, suffix)) = key.split_at_checked(self.prefix_len) else {
            return Err(Self::outside(key.cmp(prefix), len));
        };
        if head != prefix {
            return Err(Self::outside(head.cmp(prefix), len));
        }
        let hint: u32 = Self::hint(suffix);
        let (mut low, mut high): (usize, usize) = (0, len);
        while low < high {
            let middle: usize = low + (high - low) / 2;
            let order: Ordering = self.hints[middle]
                .cmp(&hint)
                .then_with(|| key_at(middle)[self.prefix_len..].cmp(suffix));
            match order {
                Ordering::Less => low = middle + 1,
                Ordering::Greater => high = middle,
                Ordering::Equal => return Ok(middle),
            }
        }
        Err(low)
    }

    /// Gets where a key goes among `len` items when the `order` of its start to the prefix isn't equal.
    fn outside(order: Ordering, len: usize) -> usize {
        match order {
            Ordering::Less | Ordering::Equal => 0,
            Ordering::Greater => len,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The keys of a test, the key it adds, and the index the key goes to.
    type Change = (&'static [&'static [u8]], &'static [u8], usize);

    /// Gets the hints of the `items`.
    fn hints_of(items: &[Vec<u8>]) -> KeyHints {
        KeyHints::of(items.len(), |index| &items[index])
    }

    #[test]
    fn search_matches_a_binary_search_of_the_keys() {
        let sets: &[&[&[u8]]] = &[
            &[],
            &[b"m"],
            &[b"ab", b"ab\0", b"ab\0\0\0\0", b"ab\0\0\0\0\x01", b"ab\x01"],
            &[
                b"user/0001",
                b"user/0002a",
                b"user/0002b",
                b"user/01",
                b"user/1",
            ],
            &[b"same/aaaa1", b"same/aaaa2", b"same/aaaa3"],
        ];
        let probes: &[&[u8]] = &[
            b"",
            b"a",
            b"ab",
            b"ab\0",
            b"ab\0\0",
            b"ab\0\0\0\0",
            b"ab\0\0\0\0\x01",
            b"ab\x01",
            b"ac",
            b"m",
            b"n",
            b"same/",
            b"same/aaaa",
            b"same/aaaa2",
            b"same/aaaa20",
            b"same/b",
            b"use",
            b"user/",
            b"user/0002",
            b"user/0002a",
            b"user/0002c",
            b"user/1",
            b"user/2",
            b"zz",
        ];
        for set in sets {
            let items: Vec<Vec<u8>> = set.iter().map(|key| key.to_vec()).collect();
            let hints: KeyHints = hints_of(&items);
            for probe in probes {
                let expected: Result<usize, usize> =
                    items.binary_search_by(|item| item[..].cmp(probe));
                let found: Result<usize, usize> =
                    hints.search(items.len(), |index| &items[index], probe);
                assert_eq!(found, expected, "set: {set:?}, probe: {probe:?}");
            }
        }
    }

    #[test]
    fn changes_keep_the_hints_of_the_items() {
        let test_cases: &[(&str, Change)] = &[
            ("same prefix", (&[b"k/1", b"k/3"], b"k/2", 1)),
            ("new first", (&[b"k/1", b"k/3"], b"a", 0)),
            ("new last", (&[b"k/1", b"k/3"], b"k/4/long", 2)),
            ("into empty", (&[], b"k", 0)),
        ];
        for (name, (keys, added, index)) in test_cases {
            let mut items: Vec<Vec<u8>> = keys.iter().map(|key| key.to_vec()).collect();
            let mut hints: KeyHints = hints_of(&items);
            items.insert(*index, added.to_vec());
            hints.insert(items.len(), *index, |at| &items[at]);
            assert_eq!(hints, hints_of(&items), "insert: {name}");
            items.remove(*index);
            hints.remove(items.len(), *index, |at| &items[at]);
            assert_eq!(hints, hints_of(&items), "remove: {name}");
        }
    }
}

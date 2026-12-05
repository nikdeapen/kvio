use crate::disk::BlockId;

/// Where the map of the free blocks of a store's file is in the file. See [FreeMap].
///
/// [FreeMap]: crate::disk::FreeMap
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub(crate) struct MapParts {
    /// The blocks of each part in turn, from the base on.
    blocks: Vec<BlockId>,

    /// The number of blocks of the base.
    base: usize,

    /// The number of blocks of the last part.
    last: usize,
}

impl MapParts {
    //! Construction

    /// Creates the [MapParts] of a map with the blocks of each of its `parts`, from the base on.
    pub(crate) fn new(parts: Vec<Vec<BlockId>>) -> Self {
        Self {
            base: parts.first().map_or(0, Vec::len),
            last: parts.last().map_or(0, Vec::len),
            blocks: parts.concat(),
        }
    }

    /// Creates the [MapParts] of this map with a part after it, which is in the `blocks`.
    pub(crate) fn with_part(&self, blocks: Vec<BlockId>) -> Self {
        let mut parts: Self = self.clone();
        parts.last = blocks.len();
        parts.blocks.extend(blocks);
        parts
    }
}

impl MapParts {
    //! Properties

    /// Gets the first block of the last part.
    pub(crate) fn last(&self) -> Option<BlockId> {
        self.last_blocks().first().copied()
    }

    /// Gets the blocks of the last part.
    pub(crate) fn last_blocks(&self) -> &[BlockId] {
        &self.blocks[self.blocks.len() - self.last..]
    }

    /// Gets the blocks of every part.
    pub(crate) fn blocks(&self) -> impl Iterator<Item = BlockId> + '_ {
        self.blocks.iter().copied()
    }

    /// Checks if the map is due for a new base, in place of a part of `count` blocks after it.
    ///
    /// # Note
    /// - It is if the parts after the base would take as many blocks as the base, or more.
    /// - So the parts take less than twice the blocks of the base.
    /// - A map with no base is due for one.
    pub(crate) fn is_due(&self, count: usize) -> bool {
        self.blocks.len() + count >= 2 * self.base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_due() {
        let test_cases: &[(&[u64], usize, bool)] = &[
            (&[], 1, true),
            (&[1], 1, true),
            (&[2], 1, false),
            (&[2], 2, true),
            (&[2, 1], 1, true),
            (&[5, 1, 2], 1, false),
            (&[5, 1, 2], 2, true),
            (&[5, 1, 2, 1], 1, true),
        ];
        for (lens, count, expected) in test_cases {
            let parts = lens.iter().map(|len| BlockId::new(9).run(*len));
            let parts: MapParts = MapParts::new(parts.collect());
            assert_eq!(parts.is_due(*count), *expected, "{lens:?}, {count}");
        }
    }

    #[test]
    fn with_part() {
        let base: MapParts = MapParts::new(vec![BlockId::new(4).run(3)]);
        assert_eq!(base.last(), Some(BlockId::new(4)));
        assert_eq!(base.last_blocks(), BlockId::new(4).run(3));
        let parts: MapParts = base.with_part(BlockId::new(9).run(2));
        assert_eq!(parts.last(), Some(BlockId::new(9)));
        assert_eq!(parts.last_blocks(), BlockId::new(9).run(2));
        let blocks: Vec<u64> = parts.blocks().map(BlockId::index).collect();
        assert_eq!(blocks, [4, 5, 6, 9, 10]);
        let expected: Vec<Vec<BlockId>> = vec![BlockId::new(4).run(3), BlockId::new(9).run(2)];
        assert_eq!(parts, MapParts::new(expected));
        let none: MapParts = MapParts::default();
        assert_eq!((none.last(), none.last_blocks().len()), (None, 0));
    }
}

use crate::disk::{BlockRuns, Encoding};
use std::ops::Range;

/// A change of the free blocks of a store's file.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) enum BlockChange {
    /// The blocks of the run were taken.
    Taken(Range<u64>),

    /// The blocks of the run were freed.
    Freed(Range<u64>),
}

impl BlockChange {
    //! Constants

    /// The length of an encoded change.
    pub(crate) const ENCODED_LEN: usize = 1 + 2 * size_of::<u64>();

    /// The tag of a change that took blocks.
    const TAKEN: u8 = 0;

    /// The tag of a change that freed blocks.
    const FREED: u8 = 1;
}

impl BlockChange {
    //! Properties

    /// Gets the block range affected by the change.
    pub(crate) fn run(&self) -> &Range<u64> {
        match self {
            Self::Taken(run) | Self::Freed(run) => run,
        }
    }
}

impl BlockChange {
    //! Apply

    /// Applies the change to the `free` blocks.
    ///
    /// # Note
    /// - It changes nothing for a block to take that isn't free, or one to free that is.
    pub(crate) fn apply(&self, free: &mut BlockRuns) {
        match self {
            Self::Taken(run) => free.remove(run.clone()),
            Self::Freed(run) => free.add(run.clone()),
        }
    }

    /// Joins the `next` change to this one, if the two are one change of a run.
    ///
    /// # Note
    /// - They are if both took or both freed, and the next one's run starts where this one's ends.
    /// - It gives if they were joined.
    pub(crate) fn join(&mut self, next: &Self) -> bool {
        let (run, next): (&mut Range<u64>, &Range<u64>) = match (self, next) {
            (Self::Taken(run), Self::Taken(next)) => (run, next),
            (Self::Freed(run), Self::Freed(next)) => (run, next),
            _ => return false,
        };
        let is_joined: bool = run.end == next.start;
        if is_joined {
            run.end = next.end;
        }
        is_joined
    }
}

impl BlockChange {
    //! Encoding

    /// Appends the encoded change to the `buffer`.
    ///
    /// # Note
    /// - It's a tag, then the first block of the run and the block after it.
    pub(crate) fn encode(&self, buffer: &mut Vec<u8>) {
        let (tag, run): (u8, &Range<u64>) = match self {
            Self::Taken(run) => (Self::TAKEN, run),
            Self::Freed(run) => (Self::FREED, run),
        };
        buffer.push(tag);
        Encoding::put_number(buffer, run.start);
        Encoding::put_number(buffer, run.end);
    }

    /// Takes a change from the front of the `bytes`.
    ///
    /// # Note
    /// - It gives `None` unless the bytes start with a whole change, whose run has a block.
    pub(crate) fn decode(bytes: &mut &[u8]) -> Option<Self> {
        let tag: u8 = Encoding::take_tag(bytes)?;
        let run: Range<u64> = Encoding::take_number(bytes)?..Encoding::take_number(bytes)?;
        match tag {
            Self::TAKEN if run.start < run.end => Some(Self::Taken(run)),
            Self::FREED if run.start < run.end => Some(Self::Freed(run)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run, as its first block and the block after it.
    type Run = (u64, u64);

    #[test]
    fn apply() {
        let test_cases: &[(BlockChange, &[Run])] = &[
            (BlockChange::Taken(4..5), &[(3, 4), (5, 6), (9, 12)]),
            (BlockChange::Taken(0..10), &[(10, 12)]),
            (BlockChange::Taken(6..9), &[(3, 6), (9, 12)]),
            (BlockChange::Freed(6..9), &[(3, 12)]),
            (BlockChange::Freed(5..7), &[(3, 7), (9, 12)]),
            (BlockChange::Freed(20..21), &[(3, 6), (9, 12), (20, 21)]),
        ];
        for (change, expected) in test_cases {
            let mut free: BlockRuns = BlockRuns::default();
            free.insert(3..6);
            free.insert(9..12);
            change.apply(&mut free);
            let runs: Vec<Run> = free.runs().map(|run| (run.start, run.end)).collect();
            assert_eq!(runs, *expected, "change: {change:?}");
        }
    }

    #[test]
    fn join() {
        let (taken, freed) = (BlockChange::Taken, BlockChange::Freed);
        let test_cases: &[(BlockChange, BlockChange, Option<BlockChange>)] = &[
            (taken(3..5), taken(5..9), Some(taken(3..9))),
            (freed(3..5), freed(5..6), Some(freed(3..6))),
            (taken(3..5), freed(5..9), None),
            (freed(3..5), taken(5..9), None),
            (taken(3..5), taken(6..9), None),
            (taken(3..5), taken(1..3), None),
            (freed(3..5), freed(4..9), None),
        ];
        for (first, next, expected) in test_cases {
            let mut joined: BlockChange = first.clone();
            let is_joined: bool = joined.join(next);
            assert_eq!(
                is_joined,
                expected.is_some(),
                "changes: {first:?}, {next:?}"
            );
            let expected: &BlockChange = expected.as_ref().unwrap_or(first);
            assert_eq!(&joined, expected, "changes: {first:?}, {next:?}");
        }
    }

    #[test]
    fn encode_then_decode() {
        for change in [BlockChange::Taken(3..5), BlockChange::Freed(7..u64::MAX)] {
            let mut bytes: Vec<u8> = Vec::default();
            change.encode(&mut bytes);
            assert_eq!(bytes.len(), BlockChange::ENCODED_LEN, "change: {change:?}");
            bytes.push(9);
            let mut rest: &[u8] = &bytes;
            assert_eq!(BlockChange::decode(&mut rest), Some(change));
            assert_eq!(rest, [9]);
        }
    }

    #[test]
    fn decode_cases() {
        let encode = |tag: u8, start: u64, end: u64| {
            let run: [u64; 2] = [start, end];
            [vec![tag], run.map(u64::to_le_bytes).concat()].concat()
        };
        let test_cases: &[(&str, Vec<u8>, bool)] = &[
            ("taken", encode(0, 3, 5), true),
            ("freed", encode(1, 3, 5), true),
            ("an unknown tag", encode(2, 3, 5), false),
            ("an empty run", encode(0, 3, 3), false),
            ("a run that falls", encode(1, 5, 3), false),
            ("short", encode(0, 3, 5)[..16].to_vec(), false),
            ("empty", Vec::default(), false),
        ];
        for (name, bytes, whole) in test_cases {
            let decoded: Option<BlockChange> = BlockChange::decode(&mut bytes.as_slice());
            assert_eq!(decoded.is_some(), *whole, "case: {name}");
        }
    }
}

use crate::Direction;
use std::ops::Bound;

/// How far a scan got, so that it can go on after it stops at a part of an index to load.
#[derive(Debug, Default)]
pub(crate) struct ScanPosition {
    /// The number of entries the scan gave.
    count: usize,

    /// The last key the scan passed, unless it stopped before it passed one.
    last: Option<Vec<u8>>,
}

impl ScanPosition {
    //! Properties

    /// Gets the number of entries the scan gave.
    pub(crate) fn count(&self) -> usize {
        self.count
    }

    /// Gets the bounds of the rest of the range between the `start` and the `end`.
    ///
    /// # Note
    /// - It's the part after the last key the scan passed, in the `direction`.
    pub(crate) fn rest<'a>(
        &'a self,
        start: Bound<&'a [u8]>,
        end: Bound<&'a [u8]>,
        direction: Direction,
    ) -> (Bound<&'a [u8]>, Bound<&'a [u8]>) {
        let Some(last) = &self.last else {
            return (start, end);
        };
        match direction {
            Direction::Forward => (Bound::Excluded(last), end),
            Direction::Reverse => (start, Bound::Excluded(last)),
        }
    }
}

impl ScanPosition {
    //! Moves

    /// Moves on past `count` more entries, and to the `last` key passed if there is one.
    pub(crate) fn advance(&mut self, count: usize, last: Option<&[u8]>) {
        self.count += count;
        if let Some(last) = last {
            self.last = Some(last.to_vec());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bounds of a range.
    type Bounds<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>);

    #[test]
    fn rest() {
        let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Included(b"a"), Bound::Unbounded);
        let mut position: ScanPosition = ScanPosition::default();
        let test_cases: &[(Direction, Bounds)] = &[
            (Direction::Forward, (Bound::Excluded(b"m"), end)),
            (Direction::Reverse, (start, Bound::Excluded(b"m"))),
        ];
        assert_eq!(position.rest(start, end, Direction::Forward), (start, end));
        position.advance(2, Some(b"m"));
        position.advance(1, None);
        assert_eq!(position.count(), 3);
        for (direction, expected) in test_cases {
            let rest: Bounds = position.rest(start, end, *direction);
            assert_eq!(rest, *expected, "direction: {direction:?}");
        }
    }
}

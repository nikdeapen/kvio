/// The direction of a [Scan](crate::Scan).
#[must_use]
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub enum Direction {
    /// From the lowest key to the highest.
    Forward,

    /// From the highest key to the lowest.
    Reverse,
}

use std::fmt::{Display, Formatter};

/// A storage error.
#[must_use]
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
#[non_exhaustive]
pub enum Error {
    /// The transaction conflicted with another.
    Conflict,

    /// The savepoint isn't in the transaction.
    UnknownSavepoint,
}

impl std::error::Error for Error {}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict => f.write_str("the transaction conflicted with another"),
            Self::UnknownSavepoint => f.write_str("the savepoint isn't in the transaction"),
        }
    }
}

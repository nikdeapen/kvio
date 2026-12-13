use std::fmt::{Display, Formatter};
use std::io;

/// A storage error.
#[must_use]
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
#[non_exhaustive]
pub enum Error {
    /// The transaction conflicted with another.
    Conflict,

    /// The savepoint isn't in the transaction.
    UnknownSavepoint,

    /// The store's file is open in another store.
    FileInUse,

    /// The file isn't a store of a format this crate knows.
    UnknownFormat,

    /// The store's file is corrupt.
    Corrupt,

    /// The store options aren't valid.
    InvalidOptions,

    /// An I/O operation failed.
    Io {
        kind: io::ErrorKind,

        /// The operating system's error code, if there is one.
        os_code: Option<i32>,
    },
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io {
            kind: error.kind(),
            os_code: error.raw_os_error(),
        }
    }
}

impl std::error::Error for Error {}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict => f.write_str("the transaction conflicted with another"),
            Self::UnknownSavepoint => f.write_str("the savepoint isn't in the transaction"),
            Self::FileInUse => f.write_str("the store's file is open in another store"),
            Self::UnknownFormat => f.write_str("the file isn't a store of a known format"),
            Self::Corrupt => f.write_str("the store's file is corrupt"),
            Self::InvalidOptions => f.write_str("the store options aren't valid"),
            Self::Io {
                kind,
                os_code: Some(code),
            } => write!(f, "I/O error: {kind} (os error {code})"),
            Self::Io {
                kind,
                os_code: None,
            } => write!(f, "I/O error: {kind}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_io() {
        let kind: Error = Error::from(io::Error::from(io::ErrorKind::NotFound));
        let os: Error = Error::from(io::Error::from_raw_os_error(2));
        assert_eq!(
            kind,
            Error::Io {
                kind: io::ErrorKind::NotFound,
                os_code: None,
            }
        );
        assert!(matches!(
            os,
            Error::Io {
                os_code: Some(2),
                ..
            }
        ));
    }

    #[test]
    fn display() {
        let kind: Error = Error::from(io::Error::from(io::ErrorKind::NotFound));
        let os: Error = Error::from(io::Error::from_raw_os_error(2));
        assert_eq!(
            Error::FileInUse.to_string(),
            "the store's file is open in another store"
        );
        assert_eq!(
            Error::UnknownFormat.to_string(),
            "the file isn't a store of a known format"
        );
        assert_eq!(Error::Corrupt.to_string(), "the store's file is corrupt");
        assert_eq!(
            Error::InvalidOptions.to_string(),
            "the store options aren't valid"
        );
        assert_eq!(kind.to_string(), "I/O error: entity not found");
        assert!(os.to_string().ends_with("(os error 2)"));
    }
}

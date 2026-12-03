use crate::Error;

/// Why a read of an [Index](crate::Index) stopped before it was done.
#[derive(Debug)]
pub(crate) enum ReadStop<M> {
    /// The read needs a part of the index that is yet to be loaded from its file.
    Missing(M),

    /// The read failed.
    Failed(Error),
}

impl<M> From<Error> for ReadStop<M> {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

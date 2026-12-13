use crate::Error;
#[cfg(test)]
use crate::disk::FaultFile;
use crate::disk::{BlockBuf, BlockFile, BlockId, StdFile};

/// The file of a [DiskStore](crate::disk::DiskStore).
#[derive(Debug)]
pub(crate) enum StoreFile {
    /// A file on the file system.
    Std(StdFile),

    /// A file in memory, with faults that a test stages.
    #[cfg(test)]
    Fault(FaultFile),
}

impl StoreFile {
    /// Waits asynchronously until all in-flight background operations finish.
    pub(crate) async fn drain(&self) {
        match self {
            Self::Std(file) => file.drain().await,
            #[cfg(test)]
            Self::Fault(_) => {}
        }
    }
}

impl BlockFile for StoreFile {
    async fn blocks(&self) -> Result<u64, Error> {
        match self {
            Self::Std(file) => file.blocks().await,
            #[cfg(test)]
            Self::Fault(file) => file.blocks().await,
        }
    }

    async fn read(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        match self {
            Self::Std(file) => file.read(first, buffer).await,
            #[cfg(test)]
            Self::Fault(file) => file.read(first, buffer).await,
        }
    }

    async fn write(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        match self {
            Self::Std(file) => file.write(first, buffer).await,
            #[cfg(test)]
            Self::Fault(file) => file.write(first, buffer).await,
        }
    }

    async fn truncate(&self, end: BlockId) -> Result<(), Error> {
        match self {
            Self::Std(file) => file.truncate(end).await,
            #[cfg(test)]
            Self::Fault(file) => file.truncate(end).await,
        }
    }

    async fn sync(&self) -> Result<(), Error> {
        match self {
            Self::Std(file) => file.sync().await,
            #[cfg(test)]
            Self::Fault(file) => file.sync().await,
        }
    }
}

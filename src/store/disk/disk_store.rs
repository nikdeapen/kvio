use crate::disk::{DiskSnapshot, DiskTransaction, FileHeader, Log, StdFile};
use crate::memory::MemoryStore;
use crate::transact::Isolation;
use crate::{Error, Store};
use std::path::Path;

/// A key-value store in a file.
///
/// # Note
/// - A commit appends its writes to a log at the end of the file.
/// - The store keeps every entry in memory as well, so they must fit there.
/// - The log only grows.
/// - A file is open in one store at a time.
/// - A failed write to the log fails the store for good. A failed store still reads.
/// - The reads of a failed store can see the commits whose log writes failed.
#[derive(Debug)]
pub struct DiskStore {
    store: MemoryStore,
    log: Log<StdFile>,
}

impl DiskStore {
    //! Construction

    /// Creates the [DiskStore] in a new file at the `path`.
    ///
    /// # Note
    /// - The file is durable once this returns.
    ///
    /// # Errors
    /// - An I/O error with `AlreadyExists` if there is a file at the `path`.
    pub async fn create(path: impl AsRef<Path>) -> Result<Self, Error> {
        let file: StdFile = StdFile::create(path.as_ref())?;
        FileHeader::write(&file).await?;
        Ok(Self {
            store: MemoryStore::new(),
            log: Log::new(file, FileHeader::END, 0),
        })
    }
}

impl Store for DiskStore {
    type Transaction<'a> = DiskTransaction<'a>;
    type Snapshot<'a> = DiskSnapshot;

    fn begin_with_isolation(&self, isolation: Isolation) -> DiskTransaction<'_> {
        DiskTransaction::new(self.store.begin_with_isolation(isolation), &self.log)
    }

    fn snapshot(&self) -> DiskSnapshot {
        DiskSnapshot::new(self.store.snapshot())
    }

    fn sequence(&self) -> u64 {
        self.store.sequence()
    }

    async fn sync(&self) -> Result<(), Error> {
        self.log.sync().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Set;
    use crate::disk::{BlockBuf, TempPath};
    use crate::store::suite::block_on;
    use crate::transact::{Durability, Transaction};
    use std::io::ErrorKind;

    /// Creates a store in a new file whose path is gone, so the file goes with the store.
    fn new_store() -> DiskStore {
        let path: TempPath = TempPath::new("suite");
        block_on(DiskStore::create(path.path())).unwrap()
    }

    /// Reads the number of blocks of the file at the `path`.
    fn blocks(path: &TempPath) -> usize {
        std::fs::read(path.path()).unwrap().len() / BlockBuf::BLOCK_SIZE
    }

    #[test]
    fn create_over_a_file() {
        let path: TempPath = TempPath::new("create_over_a_file");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let again: Error = block_on(DiskStore::create(path.path())).unwrap_err();
        assert!(matches!(
            again,
            Error::Io {
                kind: ErrorKind::AlreadyExists,
                ..
            }
        ));
        drop(store);
    }

    #[test]
    fn create_writes_header() {
        let path: TempPath = TempPath::new("create_writes_header");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let bytes: Vec<u8> = std::fs::read(path.path()).unwrap();
        assert_eq!(bytes.len(), BlockBuf::BLOCK_SIZE);
        assert_eq!(&bytes[..4], b"kvio");
        drop(store);
    }

    #[test]
    fn immediate_commit_is_logged() {
        let path: TempPath = TempPath::new("immediate_commit_is_logged");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
        assert_eq!(blocks(&path), 2);
    }

    #[test]
    fn deferred_commit_is_logged_by_sync() {
        let path: TempPath = TempPath::new("deferred_commit_is_logged_by_sync");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let transaction: DiskTransaction<'_> = store.begin();
        assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
        assert!(block_on(transaction.commit_with_durability(Durability::Deferred)).is_ok());
        assert_eq!(blocks(&path), 1);
        assert_eq!(block_on(store.sync()), Ok(()));
        assert_eq!(blocks(&path), 2);
    }

    #[test]
    fn empty_commit_logs_nothing() {
        let path: TempPath = TempPath::new("empty_commit_logs_nothing");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        let transaction: DiskTransaction<'_> = store.begin();
        assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
        assert!(block_on(transaction.commit_with_durability(Durability::Deferred)).is_ok());
        let empty: DiskTransaction<'_> = store.begin();
        assert!(block_on(empty.commit()).is_ok());
        assert_eq!(blocks(&path), 1);
    }

    crate::store::suite::store_suite!(new_store());
}

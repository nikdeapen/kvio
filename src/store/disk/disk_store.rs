use crate::disk::{DiskSnapshot, DiskTransaction, FileHeader, Log, LogRecord, StdFile, StoreFile};
use crate::memory::{KeyRange, KeyWrites, MemoryStore};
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
    log: Log<StoreFile>,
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
        Self::create_in(StoreFile::Std(file)).await
    }

    /// Creates the [DiskStore] in the `file`, which has no blocks.
    pub(crate) async fn create_in(file: StoreFile) -> Result<Self, Error> {
        FileHeader::write(&file).await?;
        Ok(Self {
            store: MemoryStore::new(),
            log: Log::new(file, FileHeader::END, 0),
        })
    }

    /// Opens the [DiskStore] in the file at the `path`, with the commits of its log.
    ///
    /// # Note
    /// - A crash can cut the log short. Then the commits before the cut are kept, and no others.
    ///
    /// # Errors
    /// - An I/O error with `NotFound` if there is no file at the `path`.
    /// - [Error::FileInUse] if the file is open in another store.
    /// - [Error::UnknownFormat] if the file isn't a store.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let file: StdFile = StdFile::open(path.as_ref())?;
        Self::open_in(StoreFile::Std(file)).await
    }

    /// Opens the [DiskStore] in the `file`, with the commits of its log.
    ///
    /// # Errors
    /// - [Error::UnknownFormat] if the file isn't a store.
    pub(crate) async fn open_in(file: StoreFile) -> Result<Self, Error> {
        FileHeader::check(&file).await?;
        let store: MemoryStore = MemoryStore::new();
        let replay = |record: LogRecord| {
            let (sequence, ranges, keys): (u64, Vec<KeyRange>, KeyWrites) = record.into_parts();
            store.replay(sequence, ranges, keys);
        };
        let log: Log<StoreFile> = Log::open(file, FileHeader::END, replay).await?;
        Ok(Self { store, log })
    }
}

impl DiskStore {
    //! Close

    /// Makes every commit durable, then closes the store's file.
    ///
    /// # Note
    /// - The file is closed, and free for another store, even if this gives an error.
    ///
    /// # Errors
    /// - The error that failed the store, unless every commit was durable before it failed.
    pub async fn close(self) -> Result<(), Error> {
        self.log.sync().await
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
    use crate::disk::{BlockBuf, FaultFile, TempPath};
    use crate::store::suite::block_on;
    use crate::transact::{Durability, Transaction};
    use crate::{Delete, DeleteRange, Direction, KeyValue, Scan, Set, SetStamped};
    use std::io::ErrorKind;
    use std::ops::Bound;

    /// Creates a store in a new file whose path is gone, so the file goes with the store.
    fn new_store() -> DiskStore {
        let path: TempPath = TempPath::new("suite");
        block_on(DiskStore::create(path.path())).unwrap()
    }

    /// Creates a store in a new file in memory.
    fn new_memory_store() -> DiskStore {
        let file: StoreFile = StoreFile::Fault(FaultFile::new());
        block_on(DiskStore::create_in(file)).unwrap()
    }

    /// Reads the number of blocks of the file at the `path`.
    fn blocks(path: &TempPath) -> usize {
        std::fs::read(path.path()).unwrap().len() / BlockBuf::BLOCK_SIZE
    }

    /// Gets every entry of the `store`.
    fn entries(store: &DiskStore) -> Vec<KeyValue> {
        let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
        block_on(store.scan(start, end, Direction::Forward, usize::MAX)).unwrap()
    }

    /// Makes an entry of the `key` and the `value`.
    fn entry(key: &[u8], value: &[u8]) -> KeyValue {
        (key.to_vec(), value.to_vec())
    }

    /// Opens the store in the file at the `path`.
    fn open(path: &TempPath) -> Result<DiskStore, Error> {
        block_on(DiskStore::open(path.path()))
    }

    /// Gets the kind of the I/O `error`.
    fn kind(error: Error) -> Option<ErrorKind> {
        match error {
            Error::Io { kind, .. } => Some(kind),
            _ => None,
        }
    }

    /// Makes commits of each kind of write in the `store`. The last one isn't durable.
    fn write_each_kind(store: &DiskStore) {
        for key in [b"a", b"b", b"c", b"d"] {
            assert_eq!(block_on(store.set(key, b"1")), Ok(()));
        }
        assert_eq!(block_on(store.delete(b"a")), Ok(()));
        let range: (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Excluded(b"b"), Bound::Included(b"c"));
        assert_eq!(block_on(store.delete_range(range.0, range.1)), Ok(()));
        assert_eq!(block_on(store.set_stamped(b"s", b"", b"2")), Ok(()));
        let transaction: DiskTransaction<'_> = store.begin();
        assert_eq!(block_on(transaction.set(b"e", b"3")), Ok(()));
        assert!(block_on(transaction.commit_with_durability(Durability::Deferred)).is_ok());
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

    #[test]
    fn reopen_keeps_commits() {
        let path: TempPath = TempPath::new("reopen_keeps_commits");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        write_each_kind(&store);
        let before: Vec<KeyValue> = entries(&store);
        assert_eq!(block_on(store.close()), Ok(()));
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(entries(&store), before);
        assert_eq!(store.sequence(), 8);
        let stamped: KeyValue = entry(&[b"s".as_slice(), &7u64.to_be_bytes()].concat(), b"2");
        let expected: Vec<KeyValue> = vec![
            entry(b"b", b"1"),
            entry(b"d", b"1"),
            entry(b"e", b"3"),
            stamped,
        ];
        assert_eq!(before, expected);
    }

    #[test]
    fn reopen_then_commit() {
        let path: TempPath = TempPath::new("reopen_then_commit");
        for (sequence, key) in [(1, b"a"), (2, b"b"), (3, b"c")] {
            let store: DiskStore = match sequence {
                1 => block_on(DiskStore::create(path.path())).unwrap(),
                _ => open(&path).unwrap(),
            };
            assert_eq!(store.sequence(), sequence - 1);
            assert_eq!(block_on(store.set(key, b"1")), Ok(()));
            assert_eq!(block_on(store.close()), Ok(()));
        }
        let store: DiskStore = open(&path).unwrap();
        let expected: Vec<KeyValue> = vec![entry(b"a", b"1"), entry(b"b", b"1"), entry(b"c", b"1")];
        assert_eq!(entries(&store), expected);
        assert_eq!(store.sequence(), 3);
    }

    #[test]
    fn open_cuts_off_a_torn_tail() {
        let path: TempPath = TempPath::new("open_cuts_off_a_torn_tail");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(store.close()), Ok(()));
        let mut bytes: Vec<u8> = std::fs::read(path.path()).unwrap();
        bytes.extend_from_slice(&[0xff; BlockBuf::BLOCK_SIZE * 3 / 2]);
        std::fs::write(path.path(), bytes).unwrap();
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(blocks(&path), 2);
        assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
        drop(store);
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(entries(&store), vec![entry(b"a", b"1"), entry(b"b", b"2")]);
    }

    #[test]
    fn open_a_missing_file() {
        let path: TempPath = TempPath::new("open_a_missing_file");
        let missing: Error = open(&path).unwrap_err();
        assert_eq!(kind(missing), Some(ErrorKind::NotFound));
    }

    #[test]
    fn open_a_file_in_use() {
        let path: TempPath = TempPath::new("open_a_file_in_use");
        let store: DiskStore = block_on(DiskStore::create(path.path())).unwrap();
        assert_eq!(open(&path).unwrap_err(), Error::FileInUse);
        assert_eq!(block_on(store.close()), Ok(()));
        let store: DiskStore = open(&path).unwrap();
        assert_eq!(open(&path).unwrap_err(), Error::FileInUse);
        drop(store);
        assert!(open(&path).is_ok());
    }

    #[test]
    fn open_a_file_that_isnt_a_store() {
        let test_cases: &[(&str, &[u8])] = &[
            ("empty", b""),
            ("text", b"key = value\n"),
            ("zeros", &[0; BlockBuf::BLOCK_SIZE * 2]),
        ];
        for (name, bytes) in test_cases {
            let path: TempPath = TempPath::new("open_a_file_that_isnt_a_store");
            std::fs::write(path.path(), bytes).unwrap();
            assert_eq!(
                open(&path).unwrap_err(),
                Error::UnknownFormat,
                "case: {name}"
            );
            assert_eq!(std::fs::read(path.path()).unwrap(), *bytes, "case: {name}");
        }
    }

    crate::store::suite::store_suite!(new_store());

    mod in_memory {
        use super::*;

        crate::store::suite::store_suite!(new_memory_store());
    }
}

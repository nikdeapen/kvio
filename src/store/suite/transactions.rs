use crate::store::suite::block_on;
use crate::transact::{Durability, Isolation, Savepoint, Transaction};
use crate::{
    CountRange, Delete, DeleteRange, Direction, Error, Exists, Get, GetMany, Scan, ScanKeys, Set,
    SetStamped, Store,
};
use std::ops::Bound;

pub(crate) fn isolation<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(transaction.isolation(), Isolation::Serializable);
    let transaction: S::Transaction<'_> = store.begin_with_isolation(Isolation::Serializable);
    assert_eq!(transaction.isolation(), Isolation::Serializable);
    let transaction: S::Transaction<'_> = store.begin_with_isolation(Isolation::Snapshot);
    assert_eq!(transaction.isolation(), Isolation::Snapshot);
}

pub(crate) fn get_own_set<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
    assert_eq!(
        block_on(transaction.get(b"key")),
        Ok(Some(b"value".to_vec()))
    );
}

pub(crate) fn get_own_delete<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.delete(b"key")), Ok(()));
    assert_eq!(block_on(transaction.get(b"key")), Ok(None));
}

pub(crate) fn writes_are_hidden_until_commit<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(store.get(b"key")), Ok(None));
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(block_on(store.get(b"key")), Ok(Some(b"value".to_vec())));
}

pub(crate) fn drop_discards_writes<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
    drop(transaction);
    assert_eq!(block_on(store.get(b"key")), Ok(None));
}

pub(crate) fn changed_read_conflicts<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"one")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"key")), Ok(Some(b"one".to_vec())));
    assert_eq!(block_on(store.set(b"key", b"two")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
    assert_eq!(block_on(store.get(b"other")), Ok(None));
}

pub(crate) fn missing_read_conflicts<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"key")), Ok(None));
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn deleted_read_conflicts<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.get(b"key")),
        Ok(Some(b"value".to_vec()))
    );
    assert_eq!(block_on(store.delete(b"key")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn reads_are_consistent<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"1")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"a")), Ok(Some(b"1".to_vec())));
    let other: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(other.set(b"a", b"2")), Ok(()));
    assert_eq!(block_on(other.set(b"b", b"2")), Ok(()));
    assert!(block_on(other.commit()).is_ok());
    // The read may conflict, or see the state from before the other commit.
    match block_on(transaction.get(b"b")) {
        Err(error) => assert_eq!(error, Error::Conflict),
        Ok(value) => assert_eq!(value, Some(b"1".to_vec())),
    }
}

pub(crate) fn get_after_unrelated_commit<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"one")), Ok(None));
    assert_eq!(block_on(store.set(b"two", b"2")), Ok(()));
    assert_eq!(block_on(transaction.get(b"two")), Ok(Some(b"2".to_vec())));
    assert_eq!(block_on(transaction.set(b"three", b"3")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn blind_writes_commit<S: Store>(store: &S) {
    let first: S::Transaction<'_> = store.begin();
    let second: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(first.set(b"key", b"one")), Ok(()));
    assert_eq!(block_on(second.set(b"key", b"two")), Ok(()));
    assert!(block_on(second.commit()).is_ok());
    assert!(block_on(first.commit()).is_ok());
    assert_eq!(block_on(store.get(b"key")), Ok(Some(b"one".to_vec())));
}

pub(crate) fn write_skew_conflicts<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"one", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"two", b"1")), Ok(()));
    let first: S::Transaction<'_> = store.begin();
    let second: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(first.get(b"one")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(first.get(b"two")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(second.get(b"one")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(second.get(b"two")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(first.set(b"one", b"0")), Ok(()));
    assert_eq!(block_on(second.set(b"two", b"0")), Ok(()));
    assert!(block_on(first.commit()).is_ok());
    assert_eq!(block_on(second.commit()), Err(Error::Conflict));
}

pub(crate) fn read_only_commit_after_change<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"key")), Ok(None));
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
}

pub(crate) fn deferred_commit<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
    let committed: Result<u64, Error> =
        block_on(transaction.commit_with_durability(Durability::Deferred));
    assert!(committed.is_ok());
    assert_eq!(block_on(store.get(b"key")), Ok(Some(b"value".to_vec())));
}

pub(crate) fn deferred_commit_conflicts<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"key")), Ok(None));
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    let committed: Result<u64, Error> =
        block_on(transaction.commit_with_durability(Durability::Deferred));
    assert_eq!(committed, Err(Error::Conflict));
    assert_eq!(block_on(store.get(b"other")), Ok(None));
}

pub(crate) fn empty_commit_after_deferred<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
    let deferred: Result<u64, Error> =
        block_on(transaction.commit_with_durability(Durability::Deferred));
    assert!(deferred.is_ok());
    let empty: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(empty.get(b"key")), Ok(Some(b"value".to_vec())));
    assert_eq!(
        block_on(empty.commit_with_durability(Durability::Immediate)),
        deferred
    );
    assert_eq!(block_on(store.get(b"key")), Ok(Some(b"value".to_vec())));
}

pub(crate) fn snapshot_reads_pin_start_version<S: Store>(store: &S) {
    let large: Vec<u8> = vec![b'x'; 8 * 1024];
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", &large)), Ok(()));
    let start: u64 = store.sequence();

    let tx: S::Transaction<'_> = store.begin_with_isolation(Isolation::Snapshot);
    assert_eq!(tx.sequence(), start);
    assert_eq!(block_on(store.set(b"a", b"2")), Ok(()));
    assert_eq!(block_on(store.delete(b"b")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));

    assert_eq!(block_on(tx.get(b"a")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(tx.get(b"b")), Ok(Some(large.clone())));
    assert_eq!(block_on(tx.exists(b"c")), Ok(false));
    assert_eq!(
        block_on(tx.get_many(&[b"a", b"b", b"c"])),
        Ok(vec![Some(b"1".to_vec()), Some(large.clone()), None])
    );
    assert_eq!(
        block_on(tx.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10)),
        Ok(vec![(b"a".to_vec(), b"1".to_vec()), (b"b".to_vec(), large)])
    );
    assert_eq!(
        block_on(tx.scan_keys(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 10)),
        Ok(vec![b"b".to_vec(), b"a".to_vec()])
    );
    assert_eq!(
        block_on(tx.count_range(Bound::Unbounded, Bound::Unbounded)),
        Ok(2)
    );
    assert_eq!(block_on(tx.set(b"d", b"4")), Ok(()));
    assert_eq!(block_on(tx.get(b"d")), Ok(Some(b"4".to_vec())));
    assert_eq!(
        block_on(tx.count_range(Bound::Unbounded, Bound::Unbounded)),
        Ok(3)
    );
    assert!(block_on(tx.commit()).is_ok());
    assert_eq!(block_on(store.get(b"a")), Ok(Some(b"2".to_vec())));
    assert_eq!(block_on(store.get(b"d")), Ok(Some(b"4".to_vec())));
}

pub(crate) fn snapshot_disjoint_writes_commit<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"one", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"two", b"1")), Ok(()));
    let first: S::Transaction<'_> = store.begin_with_isolation(Isolation::Snapshot);
    let second: S::Transaction<'_> = store.begin_with_isolation(Isolation::Snapshot);
    assert_eq!(block_on(first.get(b"one")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(first.get(b"two")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(second.get(b"one")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(second.get(b"two")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(first.set(b"one", b"0")), Ok(()));
    assert_eq!(block_on(second.set(b"two", b"0")), Ok(()));
    assert!(block_on(first.commit()).is_ok());
    assert!(block_on(second.commit()).is_ok());
    assert_eq!(block_on(store.get(b"one")), Ok(Some(b"0".to_vec())));
    assert_eq!(block_on(store.get(b"two")), Ok(Some(b"0".to_vec())));
}

pub(crate) fn snapshot_write_write_conflicts<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let first: S::Transaction<'_> = store.begin_with_isolation(Isolation::Snapshot);
    let second: S::Transaction<'_> = store.begin_with_isolation(Isolation::Snapshot);
    let third: S::Transaction<'_> = store.begin_with_isolation(Isolation::Snapshot);
    assert_eq!(block_on(first.set(b"a", b"2")), Ok(()));
    assert_eq!(block_on(second.set(b"a", b"3")), Ok(()));
    assert_eq!(
        block_on(third.delete_range(Bound::Included(b"a"), Bound::Included(b"b"))),
        Ok(())
    );
    assert!(block_on(first.commit()).is_ok());
    assert_eq!(block_on(second.commit()), Err(Error::Conflict));
    assert_eq!(block_on(third.commit()), Err(Error::Conflict));
    assert_eq!(block_on(store.get(b"a")), Ok(Some(b"2".to_vec())));
}

pub(crate) fn snapshot_read_only_commit_never_conflicts<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let start: u64 = store.sequence();
    let tx: S::Transaction<'_> = store.begin_with_isolation(Isolation::Snapshot);
    assert_eq!(block_on(store.set(b"a", b"2")), Ok(()));
    assert_eq!(block_on(tx.get(b"a")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(tx.commit()), Ok(start));
}

pub(crate) fn snapshot_savepoint_rollback_avoids_write_conflict<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let tx: S::Transaction<'_> = store.begin_with_isolation(Isolation::Snapshot);
    let savepoint: Savepoint = block_on(tx.savepoint()).unwrap();
    assert_eq!(block_on(tx.set(b"a", b"2")), Ok(()));
    assert_eq!(block_on(store.set(b"a", b"3")), Ok(()));
    assert_eq!(block_on(tx.rollback_to(savepoint)), Ok(()));
    assert_eq!(block_on(tx.set(b"b", b"4")), Ok(()));
    assert!(block_on(tx.commit()).is_ok());
    assert_eq!(block_on(store.get(b"a")), Ok(Some(b"3".to_vec())));
    assert_eq!(block_on(store.get(b"b")), Ok(Some(b"4".to_vec())));
}

pub(crate) fn snapshot_stamped_write_conflict<S: Store>(store: &S) {
    let tx: S::Transaction<'_> = store.begin_with_isolation(Isolation::Snapshot);
    let next: u64 = store.sequence() + 2;
    let colliding: Vec<u8> = [b"log/".as_slice(), &next.to_be_bytes()].concat();
    assert_eq!(block_on(store.set(&colliding, b"other")), Ok(()));
    assert_eq!(block_on(tx.set_stamped(b"log/", b"", b"entry")), Ok(()));
    assert_eq!(block_on(tx.commit()), Err(Error::Conflict));
}

use crate::store::suite::block_on;
use crate::transact::{Durability, Isolation, Transaction};
use crate::{Delete, Error, Get, Set, Store};

pub(crate) fn isolation<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(transaction.isolation(), Isolation::Serializable);
    let transaction: S::Transaction<'_> = store.begin_with_isolation(Isolation::Serializable);
    assert_eq!(transaction.isolation(), Isolation::Serializable);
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

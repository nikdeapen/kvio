use crate::store::suite::block_on;
use crate::transact::{Durability, Transaction};
use crate::{Get, Set, Snapshot, Store};

/// Sets the `key` in a transaction and gives the sequence number of its commit.
fn set<S: Store>(store: &S, key: &[u8]) -> u64 {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(key, b"value")), Ok(()));
    block_on(transaction.commit()).expect("commit")
}

pub(crate) fn commits_increase<S: Store>(store: &S) {
    let first: u64 = set(store, b"a");
    let second: u64 = set(store, b"b");
    let third: u64 = set(store, b"a");
    assert!(first < second);
    assert!(second < third);
}

pub(crate) fn deferred_commits_increase<S: Store>(store: &S) {
    let first: u64 = set(store, b"a");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"b", b"value")), Ok(()));
    let second: u64 =
        block_on(transaction.commit_with_durability(Durability::Deferred)).expect("commit");
    let third: u64 = set(store, b"c");
    assert!(first < second);
    assert!(second < third);
}

pub(crate) fn store_writes_increase<S: Store>(store: &S) {
    let before: u64 = store.snapshot().sequence();
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    let after: u64 = store.snapshot().sequence();
    assert!(before < after);
}

pub(crate) fn read_only_commit<S: Store>(store: &S) {
    let last: u64 = set(store, b"key");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.get(b"key")),
        Ok(Some(b"value".to_vec()))
    );
    assert_eq!(block_on(transaction.commit()), Ok(last));
    assert_eq!(store.snapshot().sequence(), last);
}

pub(crate) fn snapshot_has_last_commit<S: Store>(store: &S) {
    let first: u64 = set(store, b"a");
    let snapshot: S::Snapshot<'_> = store.snapshot();
    assert_eq!(snapshot.sequence(), first);
    let second: u64 = set(store, b"b");
    assert_eq!(snapshot.sequence(), first);
    assert_eq!(store.snapshot().sequence(), second);
}

pub(crate) fn snapshot_before_commit<S: Store>(store: &S) {
    let before: S::Snapshot<'_> = store.snapshot();
    let same: S::Snapshot<'_> = store.snapshot();
    assert_eq!(before.sequence(), same.sequence());
    let first: u64 = set(store, b"key");
    assert!(before.sequence() < first);
}

pub(crate) fn of_store<S: Store>(store: &S) {
    assert_eq!(store.sequence(), store.snapshot().sequence());
    let first: u64 = set(store, b"a");
    assert_eq!(store.sequence(), first);
    let second: u64 = set(store, b"b");
    assert_eq!(store.sequence(), second);
    assert_eq!(store.sequence(), store.snapshot().sequence());
}

pub(crate) fn of_store_ignores_open_transactions<S: Store>(store: &S) {
    let last: u64 = set(store, b"a");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"b", b"value")), Ok(()));
    assert_eq!(store.sequence(), last);
    drop(transaction);
    assert_eq!(store.sequence(), last);
}

pub(crate) fn of_transaction<S: Store>(store: &S) {
    let last: u64 = set(store, b"key");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.get(b"key")),
        Ok(Some(b"value".to_vec()))
    );
    assert_eq!(transaction.sequence(), last);
    assert_eq!(block_on(transaction.commit()), Ok(last));
}

pub(crate) fn of_transaction_before_its_commit<S: Store>(store: &S) {
    let last: u64 = set(store, b"a");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.get(b"a")), Ok(Some(b"value".to_vec())));
    assert_eq!(block_on(transaction.set(b"b", b"value")), Ok(()));
    assert_eq!(transaction.sequence(), last);
    let committed: u64 = block_on(transaction.commit()).expect("commit");
    assert!(last < committed);
    assert_eq!(store.sequence(), committed);
}

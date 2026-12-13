use crate::store::suite::block_on;
use crate::transact::Transaction;
use crate::{
    CountRange, Delete, DeleteRange, Direction, Error, Get, KeyValue, Scan, Set, SetStamped,
    Snapshot, Store,
};
use std::ops::Bound;

/// Makes the key of the `prefix`, the `sequence` number, and the `suffix`.
fn stamped(prefix: &[u8], sequence: u64, suffix: &[u8]) -> Vec<u8> {
    [prefix, &sequence.to_be_bytes(), suffix].concat()
}

/// Scans every entry of the `source` whose key starts with `log/`, in key order.
fn scan_log<S: Scan>(source: &S) -> Result<Vec<KeyValue>, Error> {
    block_on(source.scan(
        Bound::Included(b"log/"),
        Bound::Excluded(b"log0"),
        Direction::Forward,
        10,
    ))
}

pub(crate) fn key_holds_sequence<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"/a", b"value")),
        Ok(())
    );
    let sequence: u64 = block_on(transaction.commit()).expect("commit");
    let key: Vec<u8> = stamped(b"log/", sequence, b"/a");
    assert_eq!(block_on(store.get(&key)), Ok(Some(b"value".to_vec())));
    assert_eq!(scan_log(store), Ok(vec![(key, b"value".to_vec())]));
}

pub(crate) fn empty_prefix_and_suffix<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.set_stamped(b"", b"", b"value")),
        Ok(())
    );
    let sequence: u64 = block_on(transaction.commit()).expect("commit");
    let key: [u8; 8] = sequence.to_be_bytes();
    assert_eq!(block_on(store.get(&key)), Ok(Some(b"value".to_vec())));
}

pub(crate) fn keys_are_in_commit_order<S: Store>(store: &S) {
    let mut expected: Vec<KeyValue> = Vec::default();
    for value in [b"1", b"2", b"3"] {
        let transaction: S::Transaction<'_> = store.begin();
        let set: Result<(), Error> = block_on(transaction.set_stamped(b"log/", b"", value));
        assert_eq!(set, Ok(()), "value: {value:?}");
        let sequence: u64 = block_on(transaction.commit()).expect("commit");
        expected.push((stamped(b"log/", sequence, b""), value.to_vec()));
    }
    assert_eq!(scan_log(store), Ok(expected));
}

pub(crate) fn one_commit_shares_a_number<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"/b", b"2")),
        Ok(())
    );
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"/a", b"old")),
        Ok(())
    );
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"/a", b"1")),
        Ok(())
    );
    let sequence: u64 = block_on(transaction.commit()).expect("commit");
    let expected: Vec<KeyValue> = vec![
        (stamped(b"log/", sequence, b"/a"), b"1".to_vec()),
        (stamped(b"log/", sequence, b"/b"), b"2".to_vec()),
    ];
    assert_eq!(scan_log(store), Ok(expected));
}

pub(crate) fn hidden_from_own_reads<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"", b"value")),
        Ok(())
    );
    assert_eq!(scan_log(&transaction), Ok(Vec::default()));
    let counted: Result<u64, Error> =
        block_on(transaction.count_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(counted, Ok(0));
    assert!(block_on(transaction.commit()).is_ok());
    let stored: Result<u64, Error> =
        block_on(store.count_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(stored, Ok(1));
}

pub(crate) fn drop_discards<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"", b"value")),
        Ok(())
    );
    drop(transaction);
    assert_eq!(scan_log(store), Ok(Vec::default()));
}

pub(crate) fn delete_range_after_deletes_it<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"", b"value")),
        Ok(())
    );
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(deleted, Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(scan_log(store), Ok(Vec::default()));
    assert_eq!(block_on(store.get(b"other")), Ok(Some(b"value".to_vec())));
}

pub(crate) fn delete_range_before_keeps_it<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"log/old", b"old")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    let deleted: Result<(), Error> =
        block_on(transaction.delete_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(deleted, Ok(()));
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"", b"value")),
        Ok(())
    );
    let sequence: u64 = block_on(transaction.commit()).expect("commit");
    let expected: Vec<KeyValue> = vec![(stamped(b"log/", sequence, b""), b"value".to_vec())];
    assert_eq!(scan_log(store), Ok(expected));
}

pub(crate) fn conflicts_with_scan<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(scan_log(&transaction), Ok(Vec::default()));
    assert_eq!(block_on(store.set_stamped(b"log/", b"", b"value")), Ok(()));
    assert_eq!(block_on(transaction.set(b"other", b"value")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Err(Error::Conflict));
}

pub(crate) fn on_the_store<S: Store>(store: &S) {
    assert_eq!(block_on(store.set_stamped(b"log/", b"", b"value")), Ok(()));
    let sequence: u64 = store.snapshot().sequence();
    let expected: Vec<KeyValue> = vec![(stamped(b"log/", sequence, b""), b"value".to_vec())];
    assert_eq!(scan_log(store), Ok(expected));
}

pub(crate) fn set_and_delete_after_overwrite_it<S: Store>(store: &S) {
    let next: u64 = store.sequence() + 1;
    let key: Vec<u8> = stamped(b"log/", next, b"");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"", b"first")),
        Ok(())
    );
    assert_eq!(block_on(transaction.delete(&key)), Ok(()));
    assert_eq!(block_on(transaction.commit()), Ok(next));
    assert_eq!(block_on(store.get(&key)), Ok(None));

    let next: u64 = store.sequence() + 1;
    let key: Vec<u8> = stamped(b"log/", next, b"");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"", b"first")),
        Ok(())
    );
    assert_eq!(block_on(transaction.set(&key, b"second")), Ok(()));
    assert_eq!(block_on(transaction.commit()), Ok(next));
    assert_eq!(block_on(store.get(&key)), Ok(Some(b"second".to_vec())));

    let next: u64 = store.sequence() + 1;
    let key: Vec<u8> = stamped(b"log/", next, b"");
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"", b"first")),
        Ok(())
    );
    assert_eq!(block_on(transaction.delete(&key)), Ok(()));
    assert_eq!(
        block_on(transaction.set_stamped(b"log/", b"", b"third")),
        Ok(())
    );
    assert_eq!(block_on(transaction.commit()), Ok(next));
    assert_eq!(block_on(store.get(&key)), Ok(Some(b"third".to_vec())));
}

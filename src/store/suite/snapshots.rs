use crate::store::suite::{block_on, key_values};
use crate::transact::Transaction;
use crate::{Delete, Direction, Error, Get, KeyValue, Scan, Set, Store};
use std::ops::Bound;

pub(crate) fn of_empty_store<S: Store>(store: &S) {
    let snapshot: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(store.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(snapshot.get(b"key")), Ok(None));
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(snapshot.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert_eq!(scanned, Ok(Vec::default()));
}

pub(crate) fn keeps_old_values<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    assert_eq!(block_on(store.set(b"b", b"2")), Ok(()));
    let snapshot: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(snapshot.get(b"a")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(store.set(b"a", b"new")), Ok(()));
    assert_eq!(block_on(store.delete(b"b")), Ok(()));
    assert_eq!(block_on(store.set(b"c", b"3")), Ok(()));
    assert_eq!(block_on(snapshot.get(b"a")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(snapshot.get(b"b")), Ok(Some(b"2".to_vec())));
    assert_eq!(block_on(snapshot.get(b"c")), Ok(None));
    let scanned: Result<Vec<KeyValue>, Error> =
        block_on(snapshot.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert_eq!(scanned, Ok(key_values(&[("a", "1"), ("b", "2")])));
    let stored: Result<Vec<KeyValue>, Error> =
        block_on(store.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 10));
    assert_eq!(stored, Ok(key_values(&[("a", "new"), ("c", "3")])));
}

pub(crate) fn hides_open_transactions<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"a", b"1")), Ok(()));
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"a", b"new")), Ok(()));
    assert_eq!(block_on(transaction.set(b"b", b"2")), Ok(()));
    let before: S::Snapshot<'_> = store.snapshot();
    assert!(block_on(transaction.commit()).is_ok());
    let after: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(before.get(b"a")), Ok(Some(b"1".to_vec())));
    assert_eq!(block_on(before.get(b"b")), Ok(None));
    assert_eq!(block_on(after.get(b"a")), Ok(Some(b"new".to_vec())));
    assert_eq!(block_on(after.get(b"b")), Ok(Some(b"2".to_vec())));
}

pub(crate) fn are_separate<S: Store>(store: &S) {
    assert_eq!(block_on(store.set(b"key", b"one")), Ok(()));
    let first: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(store.set(b"key", b"two")), Ok(()));
    let second: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(store.delete(b"key")), Ok(()));
    let third: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(store.set(b"key", b"four")), Ok(()));
    assert_eq!(block_on(first.get(b"key")), Ok(Some(b"one".to_vec())));
    assert_eq!(block_on(second.get(b"key")), Ok(Some(b"two".to_vec())));
    assert_eq!(block_on(third.get(b"key")), Ok(None));
    drop(first);
    drop(third);
    assert_eq!(block_on(second.get(b"key")), Ok(Some(b"two".to_vec())));
    let fourth: S::Snapshot<'_> = store.snapshot();
    assert_eq!(block_on(fourth.get(b"key")), Ok(Some(b"four".to_vec())));
}

pub(crate) fn scan_bounds_and_limit<S: Store>(store: &S) {
    for key in [b"a", b"b", b"c", b"d"] {
        assert_eq!(block_on(store.set(key, key)), Ok(()), "key: {key:?}");
    }
    let snapshot: S::Snapshot<'_> = store.snapshot();
    for key in [b"a", b"b", b"c", b"d"] {
        assert_eq!(block_on(store.delete(key)), Ok(()), "key: {key:?}");
    }
    let middle: Result<Vec<KeyValue>, Error> = Ok(key_values(&[("b", "b"), ("c", "c")]));
    let included: Result<Vec<KeyValue>, Error> = block_on(snapshot.scan(
        Bound::Included(b"b"),
        Bound::Included(b"c"),
        Direction::Forward,
        10,
    ));
    assert_eq!(included, middle);
    let excluded: Result<Vec<KeyValue>, Error> = block_on(snapshot.scan(
        Bound::Excluded(b"a"),
        Bound::Excluded(b"d"),
        Direction::Forward,
        10,
    ));
    assert_eq!(excluded, middle);
    let limited: Result<Vec<KeyValue>, Error> = block_on(snapshot.scan(
        Bound::Included(b"b"),
        Bound::Unbounded,
        Direction::Forward,
        2,
    ));
    assert_eq!(limited, middle);
    let zero: Result<Vec<KeyValue>, Error> =
        block_on(snapshot.scan(Bound::Unbounded, Bound::Unbounded, Direction::Forward, 0));
    assert_eq!(zero, Ok(Vec::default()));
    let equal: Result<Vec<KeyValue>, Error> = block_on(snapshot.scan(
        Bound::Excluded(b"b"),
        Bound::Excluded(b"b"),
        Direction::Forward,
        10,
    ));
    assert_eq!(equal, Ok(Vec::default()));
    let backwards: Result<Vec<KeyValue>, Error> = block_on(snapshot.scan(
        Bound::Included(b"c"),
        Bound::Included(b"b"),
        Direction::Forward,
        10,
    ));
    assert_eq!(backwards, Ok(Vec::default()));
}

pub(crate) fn scan_reverse<S: Store>(store: &S) {
    for key in [b"a", b"b", b"c", b"d"] {
        assert_eq!(block_on(store.set(key, key)), Ok(()), "key: {key:?}");
    }
    let snapshot: S::Snapshot<'_> = store.snapshot();
    for key in [b"a", b"b", b"c", b"d"] {
        assert_eq!(block_on(store.delete(key)), Ok(()), "key: {key:?}");
    }
    let all: Result<Vec<KeyValue>, Error> =
        block_on(snapshot.scan(Bound::Unbounded, Bound::Unbounded, Direction::Reverse, 10));
    assert_eq!(
        all,
        Ok(key_values(&[
            ("d", "d"),
            ("c", "c"),
            ("b", "b"),
            ("a", "a")
        ]))
    );
    let middle: Result<Vec<KeyValue>, Error> = Ok(key_values(&[("c", "c"), ("b", "b")]));
    let included: Result<Vec<KeyValue>, Error> = block_on(snapshot.scan(
        Bound::Included(b"b"),
        Bound::Included(b"c"),
        Direction::Reverse,
        10,
    ));
    assert_eq!(included, middle);
    let limited: Result<Vec<KeyValue>, Error> = block_on(snapshot.scan(
        Bound::Unbounded,
        Bound::Included(b"c"),
        Direction::Reverse,
        2,
    ));
    assert_eq!(limited, middle);
}

pub(crate) fn copies_in_pages<S: Store>(store: &S) {
    let key = |number: u32| format!("key{number:03}").into_bytes();
    for number in 0..50 {
        let set: Result<(), Error> = block_on(store.set(&key(number), &[1; 40]));
        assert_eq!(set, Ok(()), "number: {number}");
    }
    let snapshot: S::Snapshot<'_> = store.snapshot();
    for number in 0..50 {
        let changed: Result<(), Error> = match number % 3 {
            0 => block_on(store.delete(&key(number))),
            1 => block_on(store.set(&key(number), &[2; 40])),
            _ => Ok(()),
        };
        assert_eq!(changed, Ok(()), "number: {number}");
    }
    let mut copied: Vec<Vec<u8>> = Vec::default();
    loop {
        let start: Bound<&[u8]> = match copied.last() {
            Some(last) => Bound::Excluded(last),
            None => Bound::Unbounded,
        };
        let page: Vec<KeyValue> =
            block_on(snapshot.scan(start, Bound::Unbounded, Direction::Forward, 7)).unwrap();
        let whole: bool = page.len() == 7;
        for (key, value) in page {
            assert_eq!(value, [1; 40], "key: {key:?}");
            copied.push(key);
        }
        if !whole {
            break;
        }
    }
    assert_eq!(copied, (0..50).map(key).collect::<Vec<Vec<u8>>>());
}

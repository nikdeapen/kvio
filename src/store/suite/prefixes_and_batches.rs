use crate::store::suite::block_on;
use crate::transact::Transaction;
use crate::{Delete, DeleteRange, Direction, KeyValue, Set, Store};

/// Tests prefix scanning, counting, and deletion including `0xff` and empty prefixes.
pub(crate) fn prefix_operations<S: Store>(store: &S) {
    block_on(store.set_many(&[
        (b"a/1", b"v1"),
        (b"a/2", b"v2"),
        (b"a0", b"other"),
        (b"\x01\xff/a", b"ff1"),
        (b"\x01\xff/b", b"ff2"),
        (b"\x02", b"next"),
        (b"\xff\xff/a", b"max1"),
        (b"\xff\xff/b", b"max2"),
    ]))
    .unwrap();

    let forward: Vec<KeyValue> =
        block_on(store.scan_prefix(b"a/", Direction::Forward, 10)).unwrap();
    assert_eq!(
        forward,
        vec![
            (b"a/1".to_vec(), b"v1".to_vec()),
            (b"a/2".to_vec(), b"v2".to_vec()),
        ]
    );
    let reverse_keys: Vec<Vec<u8>> =
        block_on(store.scan_prefix_keys(b"a/", Direction::Reverse, 10)).unwrap();
    assert_eq!(reverse_keys, vec![b"a/2".to_vec(), b"a/1".to_vec()]);
    assert_eq!(block_on(store.count_prefix(b"a/")), Ok(2));

    // Trailing 0xff byte rolls over cleanly without matching unrelated higher keys.
    let ff_keys: Vec<Vec<u8>> =
        block_on(store.scan_prefix_keys(b"\x01\xff", Direction::Forward, 10)).unwrap();
    assert_eq!(
        ff_keys,
        vec![b"\x01\xff/a".to_vec(), b"\x01\xff/b".to_vec()]
    );
    assert_eq!(block_on(store.count_prefix(b"\x01\xff")), Ok(2));

    // All-0xff prefix scans to the end of key space without overflowing.
    let max_keys: Vec<Vec<u8>> =
        block_on(store.scan_prefix_keys(b"\xff\xff", Direction::Forward, 10)).unwrap();
    assert_eq!(
        max_keys,
        vec![b"\xff\xff/a".to_vec(), b"\xff\xff/b".to_vec()]
    );

    // Empty prefix matches all keys.
    assert_eq!(block_on(store.count_prefix(b"")), Ok(8));

    // Delete prefix removes only keys with that prefix.
    block_on(store.delete_prefix(b"a/")).unwrap();
    assert_eq!(block_on(store.count_prefix(b"a/")), Ok(0));
    assert_eq!(block_on(store.get(b"a0")), Ok(Some(b"other".to_vec())));

    block_on(store.delete_prefix(b"\xff\xff")).unwrap();
    assert_eq!(block_on(store.count_prefix(b"\xff\xff")), Ok(0));
    assert_eq!(block_on(store.count_prefix(b"")), Ok(4));
}

/// Tests atomic batch writes and deletes on stores and inside transactions.
pub(crate) fn batch_writes_are_atomic<S: Store>(store: &S) {
    let start: u64 = store.sequence();
    block_on(store.set_many(&[])).unwrap();
    block_on(store.delete_many(&[])).unwrap();
    assert_eq!(store.sequence(), start);

    block_on(store.set_many(&[(b"k1", b"v1"), (b"k2", b"v2"), (b"k3", b"v3")])).unwrap();
    assert_eq!(store.sequence(), start + 1);
    assert_eq!(block_on(store.get(b"k1")), Ok(Some(b"v1".to_vec())));
    assert_eq!(block_on(store.get(b"k2")), Ok(Some(b"v2".to_vec())));
    assert_eq!(block_on(store.get(b"k3")), Ok(Some(b"v3".to_vec())));

    block_on(store.delete_many(&[b"k1", b"k3"])).unwrap();
    assert_eq!(store.sequence(), start + 2);
    assert_eq!(block_on(store.get(b"k1")), Ok(None));
    assert_eq!(block_on(store.get(b"k2")), Ok(Some(b"v2".to_vec())));
    assert_eq!(block_on(store.get(b"k3")), Ok(None));

    // Inside a transaction, batch writes buffer until commit.
    let tx = store.begin();
    block_on(tx.set_many(&[(b"t1", b"a"), (b"t2", b"b")])).unwrap();
    block_on(tx.delete_many(&[b"k2"])).unwrap();
    assert_eq!(block_on(store.get(b"t1")), Ok(None));
    assert_eq!(block_on(store.get(b"k2")), Ok(Some(b"v2".to_vec())));
    assert_eq!(block_on(tx.commit()), Ok(start + 3));
    assert_eq!(block_on(store.get(b"t1")), Ok(Some(b"a".to_vec())));
    assert_eq!(block_on(store.get(b"t2")), Ok(Some(b"b".to_vec())));
    assert_eq!(block_on(store.get(b"k2")), Ok(None));
}

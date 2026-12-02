use crate::store::suite::block_on;
use crate::transact::Transaction;
use crate::{Get, Set, Store};

pub(crate) fn empty_store<S: Store>(store: &S) {
    assert_eq!(block_on(store.sync()), Ok(()));
    assert_eq!(block_on(store.get(b"key")), Ok(None));
}

pub(crate) fn ignores_open_transactions<S: Store>(store: &S) {
    let transaction: S::Transaction<'_> = store.begin();
    assert_eq!(block_on(transaction.set(b"key", b"value")), Ok(()));
    assert_eq!(block_on(store.sync()), Ok(()));
    assert_eq!(block_on(store.get(b"key")), Ok(None));
    assert!(block_on(transaction.commit()).is_ok());
    assert_eq!(block_on(store.get(b"key")), Ok(Some(b"value".to_vec())));
}

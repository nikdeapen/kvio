use crate::store::suite::{Random, block_on};
use crate::transact::Transaction;
use crate::{
    CountRange, Direction, Error, Get, GetMany, KeyValue, Scan, Set, SetStamped, Snapshot, Store,
};
use std::ops::Bound;
use std::thread;

/// The number of threads in each test.
const THREADS: usize = 4;

/// The number of accounts in the transfer test.
const ACCOUNTS: usize = 8;

/// Converts the `value` to a number. A missing value is zero.
fn to_number(value: Option<Vec<u8>>) -> i64 {
    match value {
        Some(value) => String::from_utf8(value)
            .expect("utf-8")
            .parse()
            .expect("number"),
        None => 0,
    }
}

/// Converts the `number` to a value.
fn to_value(number: i64) -> Vec<u8> {
    number.to_string().into_bytes()
}

/// Runs the `work` on each thread at once, with the index of the thread.
fn run(work: impl Fn(usize) + Sync) {
    thread::scope(|scope| {
        for index in 0..THREADS {
            let work = &work;
            scope.spawn(move || work(index));
        }
    });
}

/// Runs the `attempt` again until it doesn't conflict.
fn retry<T>(mut attempt: impl FnMut() -> Result<T, Error>) -> T {
    loop {
        match attempt() {
            Ok(output) => return output,
            Err(error) => assert_eq!(error, Error::Conflict),
        }
    }
}

/// Adds one to the `counter` key in a transaction.
fn increment<S: Store>(store: &S) -> Result<(), Error> {
    let transaction: S::Transaction<'_> = store.begin();
    let count: i64 = to_number(block_on(transaction.get(b"counter"))?);
    block_on(transaction.set(b"counter", &to_value(count + 1)))?;
    block_on(transaction.commit())?;
    Ok(())
}

/// Gets the key of the account at the `index`.
fn account(index: usize) -> Vec<u8> {
    format!("account-{index}").into_bytes()
}

/// Moves the `amount` between two accounts in a transaction.
fn transfer<S: Store>(store: &S, from: &[u8], to: &[u8], amount: i64) -> Result<(), Error> {
    let transaction: S::Transaction<'_> = store.begin();
    let from_balance: i64 = to_number(block_on(transaction.get(from))?);
    let to_balance: i64 = to_number(block_on(transaction.get(to))?);
    block_on(transaction.set(from, &to_value(from_balance - amount)))?;
    block_on(transaction.set(to, &to_value(to_balance + amount)))?;
    block_on(transaction.commit())?;
    Ok(())
}

/// Adds up the balance of every account in the `source`.
fn total<R: Scan>(source: &R) -> Result<i64, Error> {
    let all: Bound<&[u8]> = Bound::Unbounded;
    let entries: Vec<KeyValue> = block_on(source.scan(all, all, Direction::Forward, ACCOUNTS + 1))?;
    Ok(entries
        .into_iter()
        .map(|(_, value)| to_number(Some(value)))
        .sum())
}

/// Adds up the balance of every account, which one read of the `source` gets by its key.
fn total_by_key<R: GetMany>(source: &R) -> Result<i64, Error> {
    let keys: Vec<Vec<u8>> = (0..ACCOUNTS).map(account).collect();
    let keys: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    let values: Vec<Option<Vec<u8>>> = block_on(source.get_many(&keys))?;
    Ok(values.into_iter().map(to_number).sum())
}

/// Takes one from the `key` in a transaction, if `x` and `y` add up to more than zero.
///
/// # Note
/// - It gives whether it took one.
fn withdraw<S: Store>(store: &S, key: &[u8]) -> Result<bool, Error> {
    let transaction: S::Transaction<'_> = store.begin();
    let x: i64 = to_number(block_on(transaction.get(b"x"))?);
    let y: i64 = to_number(block_on(transaction.get(b"y"))?);
    let withdrawn: bool = x + y > 0;
    if withdrawn {
        let balance: i64 = if key == b"x" { x } else { y };
        block_on(transaction.set(key, &to_value(balance - 1)))?;
    }
    block_on(transaction.commit())?;
    Ok(withdrawn)
}

pub(crate) fn increments_are_not_lost<S: Store>(store: &S) {
    const INCREMENTS: usize = 250;

    run(|_| {
        for _ in 0..INCREMENTS {
            retry(|| increment(store));
        }
    });
    let expected: i64 = (THREADS * INCREMENTS) as i64;
    assert_eq!(
        block_on(store.get(b"counter")),
        Ok(Some(to_value(expected)))
    );
}

pub(crate) fn transfers_keep_total<S: Store>(store: &S) {
    const TRANSFERS: usize = 250;
    const BALANCE: i64 = 100;

    for index in 0..ACCOUNTS {
        let set: Result<(), Error> = block_on(store.set(&account(index), &to_value(BALANCE)));
        assert_eq!(set, Ok(()), "account: {index}");
    }
    let expected: i64 = ACCOUNTS as i64 * BALANCE;
    run(|index| {
        let mut random: Random = Random::new(index as u64);
        for _ in 0..TRANSFERS {
            let from: usize = random.next_below(ACCOUNTS);
            let to: usize = (from + 1 + random.next_below(ACCOUNTS - 1)) % ACCOUNTS;
            let amount: i64 = random.next_below(10) as i64;
            retry(|| transfer(store, &account(from), &account(to), amount));
            let snapshot: S::Snapshot<'_> = store.snapshot();
            assert_eq!(total(&snapshot), Ok(expected), "thread: {index}");
            assert_eq!(total(store), Ok(expected), "thread: {index}");
            assert_eq!(total_by_key(store), Ok(expected), "thread: {index}");
        }
    });
    assert_eq!(total(store), Ok(expected));
}

pub(crate) fn snapshot_sequences_increase<S: Store>(store: &S) {
    const COMMITS: usize = 250;

    run(|index| {
        let mut last: u64 = store.snapshot().sequence();
        for _ in 0..COMMITS {
            retry(|| increment(store));
            let sequence: u64 = store.snapshot().sequence();
            assert!(last < sequence, "thread: {index}");
            last = sequence;
        }
    });
}

pub(crate) fn no_write_skew<S: Store>(store: &S) {
    const ROUNDS: usize = 200;
    const BALANCE: i64 = 2;

    // Skew can only happen when the last withdrawals race, so each round is short.
    for round in 0..ROUNDS {
        let set_x: Result<(), Error> = block_on(store.set(b"x", &to_value(BALANCE)));
        let set_y: Result<(), Error> = block_on(store.set(b"y", &to_value(BALANCE)));
        assert_eq!((set_x, set_y), (Ok(()), Ok(())), "round: {round}");
        run(|index| {
            let key: &[u8] = if index % 2 == 0 { b"x" } else { b"y" };
            while retry(|| withdraw(store, key)) {}
        });
        let x: i64 = to_number(block_on(store.get(b"x")).expect("get"));
        let y: i64 = to_number(block_on(store.get(b"y")).expect("get"));
        assert_eq!(x + y, 0, "round: {round}");
    }
}

pub(crate) fn stamped_sets_do_not_conflict<S: Store>(store: &S) {
    const SETS: usize = 250;

    // Each commit has a number of its own, so each set makes a key of its own.
    run(|index| {
        let mut last: u64 = 0;
        for _ in 0..SETS {
            let set: Result<u64, Error> = block_on(store.set_stamped(b"log/", b"", b"value"));
            let sequence: u64 = set.unwrap_or_else(|error| panic!("thread {index}: {error}"));
            assert!(sequence > last, "thread: {index}");
            last = sequence;
        }
    });
    let counted: Result<u64, Error> =
        block_on(store.count_range(Bound::Unbounded, Bound::Unbounded));
    assert_eq!(counted, Ok((THREADS * SETS) as u64));
}

use std::cell::UnsafeCell;
use std::fmt::{Debug, Formatter};
use std::hint;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, TryLockError};
use std::thread;

/// The maximum number of reader shards.
const MAX_SHARDS: usize = 64;

/// Picks the shard count for the current host as a power of two in `8..=MAX_SHARDS`.
fn shard_count() -> usize {
    thread::available_parallelism()
        .map_or(8, |count| count.get().next_power_of_two())
        .clamp(8, MAX_SHARDS)
}

/// Gets the calling thread's shard index for a table of `len` power-of-two shards.
fn shard_index(len: usize) -> usize {
    static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SHARD: usize = NEXT_SHARD.fetch_add(1, Ordering::Relaxed);
    }
    SHARD.with(|index| *index) & (len - 1)
}

/// The number of readers in one shard, on its own cache line.
#[repr(align(128))]
#[derive(Default)]
struct Shard {
    readers: AtomicUsize,
}

/// A reader-writer lock that spreads its readers across cache-line-aligned shards.
///
/// # Note
/// - A reader counts itself in its thread's shard, so concurrent reads scale across cores.
/// - A writer marks the lock as written, then waits for each shard to have no readers.
/// - A reader that finds the mark uncounts itself and waits for the writer to finish.
/// - The writers take turns through a mutex.
/// - A wait spins, then yields, then sleeps. So a short hold costs a waiter no sleep and wake.
/// - A panic while holding a write guard poisons the lock.
pub(super) struct ShardedRwLock<T> {
    writer: Mutex<()>,
    writing: AtomicBool,
    shards: Box<[Shard]>,
    sleep: Sleep,
    poisoned: AtomicBool,
    value: UnsafeCell<T>,
}

/// Where the waiters of a [ShardedRwLock] sleep once they've spun and yielded.
#[derive(Default)]
struct Sleep {
    lock: Mutex<()>,
    woken: Condvar,

    /// The number of sleeping waiters.
    sleepers: AtomicUsize,
}

// Safety: Only one writer or any number of shared readers can access `value` at a time.
unsafe impl<T: Send> Send for ShardedRwLock<T> {}
unsafe impl<T: Send + Sync> Sync for ShardedRwLock<T> {}

/// A shared read guard for a [ShardedRwLock].
pub(super) struct ShardedReadGuard<'a, T> {
    lock: &'a ShardedRwLock<T>,
    shard: &'a Shard,
}

// Safety: The guard gives only shared `&T` access while its reader is counted.
unsafe impl<T: Sync> Sync for ShardedReadGuard<'_, T> {}

/// An exclusive write guard for a [ShardedRwLock].
pub(super) struct ShardedWriteGuard<'a, T> {
    lock: &'a ShardedRwLock<T>,
    _writer: MutexGuard<'a, ()>,
    panicking: bool,
}

// Safety: The writing mark and the empty shards prevent any concurrent access to `value`.
unsafe impl<T: Sync> Sync for ShardedWriteGuard<'_, T> {}

impl<T> Deref for ShardedReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // Safety: A counted reader prevents any concurrent writer.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> Drop for ShardedReadGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.uncount(self.shard);
    }
}

impl<T> Deref for ShardedWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // Safety: The guard has exclusive access.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for ShardedWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // Safety: The guard has exclusive access.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for ShardedWriteGuard<'_, T> {
    fn drop(&mut self) {
        if !self.panicking && thread::panicking() {
            self.lock.poisoned.store(true, Ordering::Release);
        }
        self.lock.writing.store(false, Ordering::SeqCst);
        self.lock.sleep.wake_all();
    }
}

impl<T> ShardedRwLock<T> {
    //! Construction

    /// Creates a [ShardedRwLock] holding the `value`.
    pub(super) fn new(value: T) -> Self {
        Self {
            writer: Mutex::new(()),
            writing: AtomicBool::new(false),
            shards: (0..shard_count()).map(|_| Shard::default()).collect(),
            sleep: Sleep::default(),
            poisoned: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }
}

impl<T> ShardedRwLock<T> {
    //! Locks

    /// Locks for reading.
    ///
    /// # Panics
    /// - If the lock was poisoned by a panic during a write.
    pub(super) fn read(&self) -> ShardedReadGuard<'_, T> {
        self.try_read().expect("index lock poisoned")
    }

    /// Locks for reading, unless the lock is poisoned.
    pub(super) fn try_read(&self) -> Option<ShardedReadGuard<'_, T>> {
        let shard: &Shard = self.count();
        let guard: ShardedReadGuard<'_, T> = ShardedReadGuard { lock: self, shard };
        (!self.poisoned.load(Ordering::Acquire)).then_some(guard)
    }

    /// Locks for writing.
    ///
    /// # Panics
    /// - If the lock was poisoned by a panic during a write.
    pub(super) fn write(&self) -> ShardedWriteGuard<'_, T> {
        self.try_write().expect("index lock poisoned")
    }

    /// Locks for writing, unless the lock is poisoned.
    pub(super) fn try_write(&self) -> Option<ShardedWriteGuard<'_, T>> {
        let writer: MutexGuard<'_, ()> = self.lock_writer()?;
        if self.poisoned.load(Ordering::Acquire) {
            return None;
        }
        self.writing.store(true, Ordering::SeqCst);
        let guard: ShardedWriteGuard<'_, T> = ShardedWriteGuard {
            lock: self,
            _writer: writer,
            panicking: thread::panicking(),
        };
        for shard in &self.shards {
            let is_empty = || shard.readers.load(Ordering::SeqCst) == 0;
            self.sleep.wait_until(is_empty);
        }
        Some(guard)
    }
}

impl<T> ShardedRwLock<T> {
    //! Turns

    /// Counts a reader in the shard of the current thread, once no writer has the lock.
    ///
    /// # Note
    /// - A reader that finds a writer uncounts itself, so the writer goes on, then waits for it.
    fn count(&self) -> &Shard {
        let shard: &Shard = &self.shards[shard_index(self.shards.len())];
        loop {
            shard.readers.fetch_add(1, Ordering::SeqCst);
            if !self.writing.load(Ordering::SeqCst) {
                return shard;
            }
            self.uncount(shard);
            self.sleep
                .wait_until(|| !self.writing.load(Ordering::SeqCst));
        }
    }

    /// Uncounts a reader of the `shard`, and wakes a writer that waits for the shard.
    fn uncount(&self, shard: &Shard) {
        shard.readers.fetch_sub(1, Ordering::SeqCst);
        if self.writing.load(Ordering::SeqCst) {
            self.sleep.wake_all();
        }
    }

    /// Takes the writers' turn, spinning and yielding for it before it sleeps.
    ///
    /// # Note
    /// - It gives `None` if the mutex is poisoned.
    fn lock_writer(&self) -> Option<MutexGuard<'_, ()>> {
        for round in 0..Sleep::SPINS + Sleep::YIELDS {
            match self.writer.try_lock() {
                Ok(writer) => return Some(writer),
                Err(TryLockError::Poisoned(_)) => return None,
                Err(TryLockError::WouldBlock) => Sleep::pause(round),
            }
        }
        self.writer.lock().ok()
    }
}

impl Sleep {
    //! Constants

    /// The number of spins of a wait before it yields.
    const SPINS: usize = 64;

    /// The number of yields of a wait before it sleeps.
    const YIELDS: usize = 16;
}

impl Sleep {
    //! Waits

    /// Pauses for the `round` of a wait. It spins at first, longer each round, then yields.
    fn pause(round: usize) {
        if round < Self::SPINS {
            for _ in 0..1 << (round / 16) {
                hint::spin_loop();
            }
        } else {
            thread::yield_now();
        }
    }

    /// Waits until the `is_ready` check passes.
    ///
    /// # Note
    /// - It spins, then yields, then sleeps until woken. See [Sleep::wake_all].
    fn wait_until(&self, is_ready: impl Fn() -> bool) {
        for round in 0..Self::SPINS + Self::YIELDS {
            if is_ready() {
                return;
            }
            Self::pause(round);
        }
        let mut lock: MutexGuard<'_, ()> = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.sleepers.fetch_add(1, Ordering::SeqCst);
        while !is_ready() {
            lock = self.woken.wait(lock).unwrap_or_else(|e| e.into_inner());
        }
        self.sleepers.fetch_sub(1, Ordering::SeqCst);
    }

    /// Wakes the sleeping waiters, so each checks again.
    ///
    /// # Note
    /// - A change that a waiter checks for is made before this, so a waiter sees it or is woken.
    fn wake_all(&self) {
        if self.sleepers.load(Ordering::SeqCst) > 0 {
            drop(self.lock.lock().unwrap_or_else(|e| e.into_inner()));
            self.woken.notify_all();
        }
    }
}

impl<T: Debug> Debug for ShardedRwLock<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("ShardedRwLock");
        let shard: &Shard = &self.shards[shard_index(self.shards.len())];
        shard.readers.fetch_add(1, Ordering::SeqCst);
        if self.poisoned.load(Ordering::Acquire) {
            debug.field("data", &"<poisoned>");
        } else if self.writing.load(Ordering::SeqCst) {
            debug.field("data", &"<locked>");
        } else {
            // Safety: The counted reader prevents any concurrent writer.
            debug.field("data", unsafe { &*self.value.get() });
        }
        self.uncount(shard);
        debug.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn concurrent_readers_and_writers_see_consistent_state() {
        let lock: ShardedRwLock<(u64, u64)> = ShardedRwLock::new((0, 0));
        thread::scope(|scope| {
            let lock_ref: &ShardedRwLock<(u64, u64)> = &lock;
            let writers: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(move || {
                        for _ in 0..500 {
                            let mut guard = lock_ref.write();
                            guard.0 += 1;
                            guard.1 += 1;
                        }
                    })
                })
                .collect();
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(move || {
                        for _ in 0..5000 {
                            let guard = lock_ref.read();
                            assert_eq!(guard.0, guard.1);
                        }
                    })
                })
                .collect();
            for handle in writers {
                handle.join().unwrap();
            }
            for handle in readers {
                handle.join().unwrap();
            }
        });
        assert_eq!(*lock.read(), (1000, 1000));
    }

    #[test]
    fn panic_in_write_poisons_lock() {
        let lock: ShardedRwLock<u64> = ShardedRwLock::new(1);
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let mut guard = lock.write();
            *guard = 2;
            panic!("boom");
        }));
        assert!(panicked.is_err());
        assert!(lock.try_read().is_none());
        assert!(lock.try_write().is_none());
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _ = lock.read();
            }))
            .is_err()
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _ = lock.write();
            }))
            .is_err()
        );
    }

    #[test]
    fn clean_write_during_unrelated_unwind_does_not_poison_lock() {
        struct WriteOnDrop<'a>(&'a ShardedRwLock<u64>);

        impl Drop for WriteOnDrop<'_> {
            fn drop(&mut self) {
                if let Some(mut guard) = self.0.try_write() {
                    *guard += 1;
                }
            }
        }

        let lock: ShardedRwLock<u64> = ShardedRwLock::new(10);
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _cleanup: WriteOnDrop<'_> = WriteOnDrop(&lock);
            panic!("unrelated outer panic");
        }));
        assert!(panicked.is_err());
        assert_eq!(*lock.read(), 11);
        *lock.write() = 20;
        assert_eq!(*lock.read(), 20);
    }

    #[test]
    fn sleeping_readers_and_writers_are_woken() {
        let lock: ShardedRwLock<u64> = ShardedRwLock::new(0);
        thread::scope(|scope| {
            let mut writer: ShardedWriteGuard<'_, u64> = lock.write();
            let readers: Vec<_> = (0..4).map(|_| scope.spawn(|| *lock.read())).collect();
            thread::sleep(Duration::from_millis(50));
            *writer = 1;
            drop(writer);
            for reader in readers {
                assert_eq!(reader.join().unwrap(), 1);
            }

            let reader: ShardedReadGuard<'_, u64> = lock.read();
            let writer = scope.spawn(|| *lock.write() = 2);
            thread::sleep(Duration::from_millis(50));
            assert_eq!(*reader, 1);
            drop(reader);
            writer.join().unwrap();
            assert_eq!(*lock.read(), 2);
        });
    }
}

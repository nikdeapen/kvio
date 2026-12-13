use std::cell::UnsafeCell;
use std::fmt::{Debug, Formatter};
use std::mem::MaybeUninit;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};

/// The maximum number of reader lock shards.
const MAX_SHARDS: usize = 64;

/// Picks the shard count for the current host as a power of two in `8..=MAX_SHARDS`.
fn shard_count() -> usize {
    std::thread::available_parallelism()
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

/// One reader-writer lock shard on its own cache line.
#[repr(align(128))]
struct Shard(RwLock<()>);

/// A reader-writer lock that spreads reader locks across cache-line-aligned shards.
///
/// # Note
/// - Readers only write to their own thread's shard, so concurrent reads scale across cores.
/// - Writers lock every shard in order under an exclusive mutex, so they never deadlock.
/// - A panic while holding a write guard poisons the lock.
pub(super) struct ShardedRwLock<T> {
    writer: Mutex<()>,
    shards: Box<[Shard]>,
    poisoned: AtomicBool,
    value: UnsafeCell<T>,
}

// Safety: Only one writer or any number of shared readers can access `value` at a time.
unsafe impl<T: Send> Send for ShardedRwLock<T> {}
unsafe impl<T: Send + Sync> Sync for ShardedRwLock<T> {}

/// A shared read guard for a [ShardedRwLock].
pub(super) struct ShardedReadGuard<'a, T> {
    _guard: RwLockReadGuard<'a, ()>,
    value: *const T,
}

// Safety: The guard gives only shared `&T` access while the shard read lock is held.
unsafe impl<T: Sync> Sync for ShardedReadGuard<'_, T> {}

impl<T> Deref for ShardedReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // Safety: The shard read guard prevents any concurrent writer.
        unsafe { &*self.value }
    }
}

/// Holds initialized shard write guards without zero-initializing unused slots.
struct ShardWriteGuards<'a> {
    guards: [MaybeUninit<RwLockWriteGuard<'a, ()>>; MAX_SHARDS],
    acquired: usize,
}

impl<'a> ShardWriteGuards<'a> {
    /// Creates an empty guard set without zeroing storage.
    fn new() -> Self {
        Self {
            guards: [const { MaybeUninit::uninit() }; MAX_SHARDS],
            acquired: 0,
        }
    }

    /// Stores one newly acquired shard write guard.
    fn push(&mut self, guard: RwLockWriteGuard<'a, ()>) {
        debug_assert!(self.acquired < MAX_SHARDS);
        self.guards[self.acquired].write(guard);
        self.acquired += 1;
    }
}

impl Drop for ShardWriteGuards<'_> {
    fn drop(&mut self) {
        for guard in self.guards[..self.acquired].iter_mut().rev() {
            // Safety: Entries in `0..self.acquired` were initialized by `push`.
            unsafe { guard.assume_init_drop() };
        }
    }
}

/// An exclusive write guard for a [ShardedRwLock].
pub(super) struct ShardedWriteGuard<'a, T> {
    _guards: ShardWriteGuards<'a>,
    _writer: MutexGuard<'a, ()>,
    poisoned: &'a AtomicBool,
    panicking: bool,
    value: *mut T,
}

// Safety: Exclusive shard locks prevent any concurrent access to `value`.
unsafe impl<T: Sync> Sync for ShardedWriteGuard<'_, T> {}

impl<T> Deref for ShardedWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // Safety: All shards are write-locked, so this guard has exclusive access.
        unsafe { &*self.value }
    }
}

impl<T> DerefMut for ShardedWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // Safety: All shards are write-locked, so this guard has exclusive access.
        unsafe { &mut *self.value }
    }
}

impl<T> Drop for ShardedWriteGuard<'_, T> {
    fn drop(&mut self) {
        if !self.panicking && std::thread::panicking() {
            self.poisoned.store(true, Ordering::Release);
        }
    }
}

impl<T> ShardedRwLock<T> {
    //! Construction

    /// Creates a [ShardedRwLock] holding the `value`.
    pub(super) fn new(value: T) -> Self {
        let count: usize = shard_count();
        let shards: Box<[Shard]> = (0..count)
            .map(|_| Shard(RwLock::new(())))
            .collect::<Vec<Shard>>()
            .into_boxed_slice();
        Self {
            writer: Mutex::new(()),
            shards,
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
        let shard: &Shard = &self.shards[shard_index(self.shards.len())];
        let guard: RwLockReadGuard<'_, ()> = shard.0.read().ok()?;
        if self.poisoned.load(Ordering::Acquire) {
            return None;
        }
        Some(ShardedReadGuard {
            _guard: guard,
            value: self.value.get(),
        })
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
        let writer: MutexGuard<'_, ()> = self.writer.lock().ok()?;
        if self.poisoned.load(Ordering::Acquire) {
            return None;
        }
        let mut guards: ShardWriteGuards<'_> = ShardWriteGuards::new();
        for shard in &self.shards {
            guards.push(shard.0.write().ok()?);
        }
        Some(ShardedWriteGuard {
            _guards: guards,
            _writer: writer,
            poisoned: &self.poisoned,
            panicking: std::thread::panicking(),
            value: self.value.get(),
        })
    }
}

impl<T: Debug> Debug for ShardedRwLock<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("ShardedRwLock");
        if self.poisoned.load(Ordering::Acquire) {
            debug.field("data", &"<poisoned>");
        } else {
            let shard: &Shard = &self.shards[shard_index(self.shards.len())];
            match shard.0.try_read() {
                Ok(_guard) => {
                    if self.poisoned.load(Ordering::Acquire) {
                        debug.field("data", &"<poisoned>");
                    } else {
                        // Safety: The shard read guard prevents any concurrent writer.
                        debug.field("data", unsafe { &*self.value.get() });
                    }
                }
                Err(TryLockError::Poisoned(_)) => {
                    debug.field("data", &"<poisoned>");
                }
                Err(TryLockError::WouldBlock) => {
                    debug.field("data", &"<locked>");
                }
            }
        }
        debug.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::thread;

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
}

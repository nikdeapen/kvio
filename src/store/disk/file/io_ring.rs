use crate::Error;
use crate::disk::{BlockBuf, BlockId, FileOp, IoJob, IoSlot};
use io_uring::{IoUring, opcode, squeue, types};
use std::cell::Cell;
use std::io;
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;

/// The process-wide io_uring rings that run the reads, writes and syncs of each `StdFile` on Linux.
///
/// # Note
/// - A thread submits to one ring, picked in turn at its first submit.
/// - A submit reaps the ring's completions if no other thread does, so a read of cached data
///   completes without a thread hop.
/// - A reaper thread of each ring waits for the other completions and wakes their futures.
/// - The jobs that a ring doesn't run go to the [IoPool](crate::disk::IoPool).
/// - The rings are made at the first use. If the kernel refuses them, each job goes to the pool.
pub(crate) struct IoRings {
    rings: Vec<IoRing>,

    /// The count of the threads that picked a ring.
    turns: AtomicUsize,
}

/// An io_uring ring of the [IoRings].
struct IoRing {
    ring: IoUring,

    /// Guards the submission queue.
    submit: Mutex<()>,

    /// Guards the completion queue.
    complete: Mutex<()>,
}

/// An operation in a ring, which owns what the kernel uses until it completes.
///
/// # Note
/// - It's boxed, and its address is the entry's user data.
/// - It's dropped once the completion is taken, so the buffer and the file outlive the kernel's use.
enum RingOp {
    /// A read of the blocks from the `first` on into the `buffer`.
    Read {
        op: FileOp,
        first: BlockId,
        buffer: BlockBuf,
        slot: Arc<IoSlot<Result<BlockBuf, Error>>>,
    },

    /// A write of the `buffer` to the blocks from the `first` on.
    Write {
        op: FileOp,
        first: BlockId,
        buffer: BlockBuf,
        slot: Arc<IoSlot<Result<BlockBuf, Error>>>,
    },

    /// A data sync of the file.
    Sync {
        op: FileOp,
        slot: Arc<IoSlot<Result<(), Error>>>,
    },
}

impl IoRings {
    //! Constants

    /// The number of entries of a ring's submission queue.
    const ENTRIES: u32 = 256;

    /// The most rings.
    const MAX_RINGS: usize = 4;
}

impl IoRings {
    //! Construction

    /// Gets the process-wide rings, or `None` if the kernel refuses io_uring.
    pub(crate) fn global() -> Option<&'static Self> {
        static RINGS: OnceLock<Option<&'static IoRings>> = OnceLock::new();
        *RINGS.get_or_init(Self::start)
    }

    /// Makes a ring for each core within the bounds, and starts their reaper threads.
    fn start() -> Option<&'static Self> {
        let count: usize = thread::available_parallelism()
            .map_or(1, |count| count.get())
            .clamp(1, Self::MAX_RINGS);
        let rings: Vec<IoRing> = (0..count)
            .map(|_| IoRing::new(Self::ENTRIES))
            .collect::<io::Result<_>>()
            .ok()?;
        let rings: &'static Self = Box::leak(Box::new(Self {
            rings,
            turns: AtomicUsize::default(),
        }));
        for (index, ring) in rings.rings.iter().enumerate() {
            let spawned = thread::Builder::new()
                .name(format!("kvio-ring-{index}"))
                .spawn(move || ring.reap_forever());
            if spawned.is_err() {
                return None;
            }
        }
        Some(rings)
    }
}

impl IoRings {
    //! Jobs

    /// Submits the `job` if a ring runs its kind, or gives it back.
    pub(crate) fn submit(&self, job: IoJob) -> Result<(), IoJob> {
        let op: RingOp = match job {
            IoJob::Read {
                op,
                first,
                buffer,
                slot,
            } => RingOp::Read {
                op,
                first,
                buffer,
                slot,
            },
            IoJob::Write {
                op,
                first,
                buffer,
                slot,
            } => RingOp::Write {
                op,
                first,
                buffer,
                slot,
            },
            IoJob::Sync { op, slot } => RingOp::Sync { op, slot },
            job => return Err(job),
        };
        let ring: &IoRing = self.ring();
        ring.push(op);
        ring.try_reap();
        Ok(())
    }

    /// Gets the ring of the current thread.
    fn ring(&self) -> &IoRing {
        thread_local! {
            static TURN: Cell<Option<usize>> = const { Cell::new(None) };
        }
        let turn: usize = TURN.with(|turn| match turn.get() {
            Some(turn) => turn,
            None => {
                let next: usize = self.turns.fetch_add(1, Ordering::Relaxed);
                turn.set(Some(next));
                next
            }
        });
        &self.rings[turn % self.rings.len()]
    }
}

impl IoRing {
    //! Construction

    /// Makes a ring with the number of `entries`.
    fn new(entries: u32) -> io::Result<Self> {
        Ok(Self {
            ring: IoUring::new(entries)?,
            submit: Mutex::default(),
            complete: Mutex::default(),
        })
    }
}

impl IoRing {
    //! Submits

    /// Locks the `mutex`, even if a panic poisoned it, since it guards no data.
    fn lock(mutex: &Mutex<()>) -> MutexGuard<'_, ()> {
        mutex.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Submits the `op` to the kernel.
    ///
    /// # Note
    /// - If the submission fails, the op completes with the error.
    fn push(&self, op: RingOp) {
        let entry: squeue::Entry = op.entry();
        let op: *mut RingOp = Box::into_raw(Box::new(op));
        let entry: squeue::Entry = entry.user_data(op as u64);
        let _guard: MutexGuard<'_, ()> = Self::lock(&self.submit);
        // SAFETY: The submit lock is held, so no other submission queue exists.
        let mut queue = unsafe { self.ring.submission_shared() };
        // SAFETY: The op owns the buffer and the file of the entry until its completion is taken.
        while unsafe { queue.push(&entry) }.is_err() {
            queue.sync();
            if let Err(error) = self.ring.submit() {
                drop(queue);
                // SAFETY: The entry wasn't pushed, so the kernel never saw the op.
                let op: Box<RingOp> = unsafe { Box::from_raw(op) };
                op.complete(-error.raw_os_error().unwrap_or(0));
                return;
            }
            queue.sync();
        }
        queue.sync();
        drop(queue);
        let _ = self.ring.submit();
    }
}

impl IoRing {
    //! Completions

    /// Reaps the completions of the ring forever, waiting for each.
    fn reap_forever(&self) {
        loop {
            match self.ring.submit_and_wait(1) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::ResourceBusy => {}
                Err(_) => thread::yield_now(),
            }
            self.reap(Self::lock(&self.complete));
        }
    }

    /// Reaps the completions of the ring, unless another thread is reaping them.
    fn try_reap(&self) {
        if let Ok(guard) = self.complete.try_lock() {
            self.reap(guard);
        }
    }

    /// Takes each completion of the ring and completes its op, while the `_guard` is held.
    fn reap(&self, _guard: MutexGuard<'_, ()>) {
        // SAFETY: The complete lock is held, so no other completion queue exists.
        let mut queue = unsafe { self.ring.completion_shared() };
        queue.sync();
        while !queue.is_empty() {
            for entry in &mut queue {
                // SAFETY: Each user data is an op boxed by a push, and it completes once.
                let op: Box<RingOp> = unsafe { Box::from_raw(entry.user_data() as *mut RingOp) };
                let _ = catch_unwind(AssertUnwindSafe(|| op.complete(entry.result())));
            }
            queue.sync();
        }
    }
}

impl RingOp {
    //! Entries

    /// Makes the submission entry of the op.
    fn entry(&self) -> squeue::Entry {
        match self {
            Self::Read {
                op, first, buffer, ..
            } => {
                let len: u32 = u32::try_from(buffer.as_bytes().len()).unwrap_or(u32::MAX);
                let address: *mut u8 = buffer.as_bytes().as_ptr().cast_mut();
                opcode::Read::new(types::Fd(op.file.as_raw_fd()), address, len)
                    .offset(first.offset())
                    .build()
            }
            Self::Write {
                op, first, buffer, ..
            } => {
                let len: u32 = u32::try_from(buffer.as_bytes().len()).unwrap_or(u32::MAX);
                let address: *const u8 = buffer.as_bytes().as_ptr();
                opcode::Write::new(types::Fd(op.file.as_raw_fd()), address, len)
                    .offset(first.offset())
                    .build()
            }
            Self::Sync { op, .. } => opcode::Fsync::new(types::Fd(op.file.as_raw_fd()))
                .flags(types::FsyncFlags::DATASYNC)
                .build(),
        }
    }
}

impl RingOp {
    //! Completion

    /// Completes the op with the `result` of its entry, and wakes its future.
    ///
    /// # Note
    /// - A read or write that the kernel did in part does the rest in place.
    /// - So a buffer longer than an entry can name is read or written in whole too.
    /// - The file handle and its guard drop before the future is woken.
    fn complete(self, result: i32) {
        match self {
            Self::Read {
                op,
                first,
                mut buffer,
                slot,
            } => slot.finish_with(|| {
                let done: usize = Self::done(result)?;
                let rest: &mut [u8] = &mut buffer.as_bytes_mut()[done..];
                op.file.read_exact_at(rest, first.offset() + done as u64)?;
                drop(op);
                Ok(buffer)
            }),
            Self::Write {
                op,
                first,
                buffer,
                slot,
            } => slot.finish_with(|| {
                let done: usize = Self::done(result)?;
                let rest: &[u8] = &buffer.as_bytes()[done..];
                op.file.write_all_at(rest, first.offset() + done as u64)?;
                drop(op);
                Ok(buffer)
            }),
            Self::Sync { op, slot } => slot.finish_with(|| {
                Self::done(result)?;
                drop(op);
                Ok(())
            }),
        }
    }

    /// Gets the number of bytes done from the `result` of an entry, or its error.
    fn done(result: i32) -> Result<usize, Error> {
        match usize::try_from(result) {
            Ok(done) => Ok(done),
            Err(_) => Err(Error::from(io::Error::from_raw_os_error(-result))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BlockFile, StdFile, TempPath};
    use crate::store::suite::block_on;

    /// Creates a buffer of the number of `blocks` with every byte set to the `byte`.
    fn filled(blocks: usize, byte: u8) -> BlockBuf {
        let mut buffer: BlockBuf = BlockBuf::new(blocks);
        buffer.as_bytes_mut().fill(byte);
        buffer
    }

    #[test]
    fn the_rings_start() {
        assert!(IoRings::global().is_some());
    }

    #[test]
    fn reads_and_writes_go_through_a_ring() {
        let path: TempPath = TempPath::new("reads_and_writes_go_through_a_ring");
        let file: StdFile = StdFile::create(path.path()).unwrap();
        for index in 0..64u8 {
            let first: BlockId = BlockId::new(index as u64 * 2);
            block_on(file.write(first, filled(2, index))).unwrap();
        }
        block_on(file.sync()).unwrap();
        for index in 0..64u8 {
            let first: BlockId = BlockId::new(index as u64 * 2);
            let read: BlockBuf = block_on(file.read(first, BlockBuf::new(2))).unwrap();
            assert!(
                read.as_bytes() == filled(2, index).as_bytes(),
                "index: {index}"
            );
        }
    }

    #[test]
    fn a_read_past_the_end_fails() {
        let path: TempPath = TempPath::new("a_read_past_the_end_fails_in_a_ring");
        let file: StdFile = StdFile::create(path.path()).unwrap();
        block_on(file.write(BlockId::new(0), filled(1, 1))).unwrap();
        let past: Error = block_on(file.read(BlockId::new(0), BlockBuf::new(2))).unwrap_err();
        assert!(
            matches!(
                past,
                Error::Io {
                    kind: io::ErrorKind::UnexpectedEof,
                    ..
                }
            ),
            "{past:?}"
        );
    }

    #[test]
    fn many_threads_read_through_the_rings() {
        let path: TempPath = TempPath::new("many_threads_read_through_the_rings");
        let file: Arc<StdFile> = Arc::new(StdFile::create(path.path()).unwrap());
        block_on(file.write(BlockId::new(0), filled(64, 5))).unwrap();
        let threads: Vec<thread::JoinHandle<()>> = (0..8u64)
            .map(|index| {
                let file: Arc<StdFile> = file.clone();
                thread::spawn(move || {
                    for read in 0..200u64 {
                        let first: BlockId = BlockId::new((index * 7 + read) % 64);
                        let buffer: BlockBuf =
                            block_on(file.read(first, BlockBuf::new(1))).unwrap();
                        assert!(buffer.as_bytes() == filled(1, 5).as_bytes());
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
    }
}

use crate::disk::{StoreHeader, Waiters};
use std::future::poll_fn;
use std::sync::{Mutex, MutexGuard};
use std::task::Poll;

/// The header of a store's latest checkpoint, and the turns to write the next one.
///
/// # Note
/// - One task writes a checkpoint at a time. The others wait for their turn.
/// - An early write of pages takes a turn too, so it never runs with a checkpoint.
#[derive(Debug)]
pub(crate) struct Checkpoints {
    state: Mutex<CheckpointsState>,
}

/// The latest header of [Checkpoints], and its turns.
#[derive(Debug)]
struct CheckpointsState {
    /// The header of the latest checkpoint.
    latest: StoreHeader,

    /// The number to assign to the next header write attempt.
    ///
    /// # Note
    /// - Starts at `latest.number + 1`.
    /// - Advances by [StoreHeader::PLACES] when a header write starts so a dropped write keeps
    ///   the next attempt on the same slot with a strictly higher number.
    next_number: u64,

    /// Whether a task has the turn.
    writing: bool,

    /// The tasks that wait for the turn.
    waiters: Waiters,

    /// Whether the tasks that wait for newer checkpoints are stopped.
    stopped: bool,

    /// The tasks that wait for a newer checkpoint.
    newer: Waiters,
}

/// The turn of a task to write the next checkpoint of a store.
///
/// # Note
/// - Dropping it lets another task write one.
#[derive(Debug)]
pub(crate) struct CheckpointTurn<'a> {
    checkpoints: &'a Checkpoints,
}

impl Checkpoints {
    //! Construction

    /// Creates the [Checkpoints] whose latest one has the `latest` header.
    pub(crate) fn new(latest: StoreHeader) -> Self {
        let state: CheckpointsState = CheckpointsState {
            next_number: latest.number + 1,
            latest,
            writing: false,
            waiters: Waiters::default(),
            stopped: false,
            newer: Waiters::default(),
        };
        Self {
            state: Mutex::new(state),
        }
    }
}

impl Checkpoints {
    //! Conversion

    /// Converts the checkpoints into the latest header and the next header number to write.
    pub(crate) fn into_parts(self) -> (StoreHeader, u64) {
        let state: CheckpointsState = self.state.into_inner().expect("checkpoints lock poisoned");
        (state.latest, state.next_number)
    }
}

impl Checkpoints {
    //! Locks

    /// Locks the state.
    fn state(&self) -> MutexGuard<'_, CheckpointsState> {
        self.state.lock().expect("checkpoints lock poisoned")
    }
}

impl Checkpoints {
    //! Properties

    /// Gets the header of the latest checkpoint.
    pub(crate) fn latest(&self) -> StoreHeader {
        self.state().latest
    }
}

impl Checkpoints {
    //! Turns

    /// Waits for the turn to write the next checkpoint.
    pub(crate) fn turn(&self) -> impl Future<Output = CheckpointTurn<'_>> + Send {
        poll_fn(move |context| {
            let mut state: MutexGuard<CheckpointsState> = self.state();
            if state.writing {
                state.waiters.add_waker(context.waker());
                return Poll::Pending;
            }
            state.writing = true;
            Poll::Ready(CheckpointTurn { checkpoints: self })
        })
    }
}

impl Checkpoints {
    //! Newer Checkpoints

    /// Waits until the latest checkpoint's header has a number other than the `number`.
    ///
    /// # Note
    /// - It gives `false` once the waits are stopped. See [Checkpoints::stop_newer].
    pub(crate) fn newer(&self, number: u64) -> impl Future<Output = bool> + Send {
        poll_fn(move |context| {
            let mut state: MutexGuard<CheckpointsState> = self.state();
            if state.stopped {
                return Poll::Ready(false);
            }
            if state.latest.number != number {
                return Poll::Ready(true);
            }
            state.newer.add_waker(context.waker());
            Poll::Pending
        })
    }

    /// Checks whether the waits for newer checkpoints are stopped.
    pub(crate) fn is_stopped(&self) -> bool {
        self.state().stopped
    }

    /// Stops the tasks that wait for newer checkpoints, and wakes them.
    pub(crate) fn stop_newer(&self) {
        let newer: Waiters = {
            let mut state: MutexGuard<CheckpointsState> = self.state();
            state.stopped = true;
            state.newer.take()
        };
        newer.wake_all();
    }
}

impl Checkpoints {
    //! Early Writes

    /// Takes the turn to write the next checkpoint, unless a task has it.
    pub(crate) fn try_turn(&self) -> Option<CheckpointTurn<'_>> {
        let mut state: MutexGuard<CheckpointsState> = self.state();
        if state.writing {
            return None;
        }
        state.writing = true;
        Some(CheckpointTurn { checkpoints: self })
    }
}

impl CheckpointTurn<'_> {
    //! Latest

    /// Gets the header of the latest checkpoint.
    pub(crate) fn header(&self) -> StoreHeader {
        self.checkpoints.state().latest
    }

    /// Checks whether a dropped header write may have landed without being confirmed.
    pub(crate) fn has_unconfirmed_header(&self) -> bool {
        let state: MutexGuard<CheckpointsState> = self.checkpoints.state();
        state.next_number != state.latest.number + 1
    }

    /// Gets the next header number to assign.
    pub(crate) fn next_number(&self) -> u64 {
        self.checkpoints.state().next_number
    }

    /// Reserves the number for a header write attempt, advancing `next_number` on the same slot.
    pub(crate) fn take_number(&self) -> u64 {
        let mut state: MutexGuard<CheckpointsState> = self.checkpoints.state();
        let number: u64 = state.next_number;
        state.next_number += StoreHeader::PLACES;
        number
    }

    /// Makes the checkpoint with the `header` the latest one.
    pub(crate) fn replace(&self, header: StoreHeader) {
        let newer: Waiters = {
            let mut state: MutexGuard<CheckpointsState> = self.checkpoints.state();
            state.latest = header;
            state.next_number = header.number + 1;
            state.newer.take()
        };
        newer.wake_all();
    }
}

impl Drop for CheckpointTurn<'_> {
    fn drop(&mut self) {
        let waiters: Waiters = {
            let Ok(mut state) = self.checkpoints.state.lock() else {
                return;
            };
            state.writing = false;
            state.waiters.take()
        };
        waiters.wake_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BlockId, LogPosition};
    use crate::store::suite::{WakeFlag, block_on};
    use std::pin::{Pin, pin};
    use std::sync::Arc;
    use std::task::{Context, Waker};

    /// Makes the header with the `number`.
    fn header(number: u64) -> StoreHeader {
        StoreHeader {
            number,
            sequence: number,
            root: BlockId::new(2),
            map: BlockId::new(3),
            log: LogPosition {
                segment: BlockId::new(3),
                block: 0,
                sequence: number,
            },
            salt: 0x5A17,
        }
    }

    #[test]
    fn turn_waits_for_the_one_before() {
        let checkpoints: Checkpoints = Checkpoints::new(header(0));
        let first: CheckpointTurn<'_> = block_on(checkpoints.turn());
        let mut second: Pin<&mut _> = pin!(checkpoints.turn());
        let flag: Arc<WakeFlag> = Arc::new(WakeFlag::default());
        let waker: Waker = Waker::from(flag.clone());
        let mut context: Context = Context::from_waker(&waker);
        assert!(second.as_mut().poll(&mut context).is_pending());
        assert!(!flag.is_woken());
        drop(first);
        assert!(flag.is_woken());
        assert!(second.as_mut().poll(&mut context).is_ready());
    }

    #[test]
    fn drop_wakes_waiters_after_releasing_the_lock() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::Wake;

        struct Reentrant {
            checkpoints: Arc<Checkpoints>,
            woken: AtomicBool,
        }

        impl Wake for Reentrant {
            fn wake(self: Arc<Self>) {
                let _ = self.checkpoints.latest();
                self.woken.store(true, Ordering::Release);
            }
        }

        let checkpoints: Arc<Checkpoints> = Arc::new(Checkpoints::new(header(0)));
        let first: CheckpointTurn<'_> = block_on(checkpoints.turn());
        let mut second: Pin<&mut _> = pin!(checkpoints.turn());
        let reentrant: Arc<Reentrant> = Arc::new(Reentrant {
            checkpoints: checkpoints.clone(),
            woken: AtomicBool::new(false),
        });
        let waker: Waker = Waker::from(reentrant.clone());
        let mut context: Context = Context::from_waker(&waker);
        assert!(second.as_mut().poll(&mut context).is_pending());
        drop(first);
        assert!(reentrant.woken.load(Ordering::Acquire));
    }

    #[test]
    fn replace_the_latest() {
        let checkpoints: Checkpoints = Checkpoints::new(header(0));
        let turn: CheckpointTurn<'_> = block_on(checkpoints.turn());
        assert_eq!(turn.header(), header(0));
        assert_eq!(turn.take_number(), 1);
        turn.replace(header(1));
        assert_eq!(turn.header(), header(1));
        drop(turn);
        assert_eq!(checkpoints.into_parts(), (header(1), 2));
    }

    #[test]
    fn dropped_header_advances_number_on_same_slot() {
        let checkpoints: Checkpoints = Checkpoints::new(header(0));
        {
            let turn: CheckpointTurn<'_> = block_on(checkpoints.turn());
            assert_eq!(turn.take_number(), 1);
        }
        {
            let turn: CheckpointTurn<'_> = block_on(checkpoints.turn());
            assert_eq!(turn.take_number(), 3);
        }
        let turn: CheckpointTurn<'_> = block_on(checkpoints.turn());
        let number: u64 = turn.take_number();
        assert_eq!(number, 5);
        assert_eq!(header(number).place(), header(1).place());
        turn.replace(header(number));
        drop(turn);
        assert_eq!(checkpoints.into_parts(), (header(5), 6));
    }

    #[test]
    fn newer_waits_for_a_replaced_header_or_a_stop() {
        let checkpoints: Checkpoints = Checkpoints::new(header(0));
        assert!(block_on(checkpoints.newer(7)));
        let flag: Arc<WakeFlag> = Arc::new(WakeFlag::default());
        let waker: Waker = Waker::from(flag.clone());
        let mut context: Context = Context::from_waker(&waker);
        let mut newer: Pin<&mut _> = pin!(checkpoints.newer(0));
        assert!(newer.as_mut().poll(&mut context).is_pending());
        block_on(checkpoints.turn()).replace(header(1));
        assert!(flag.is_woken());
        assert_eq!(newer.as_mut().poll(&mut context), Poll::Ready(true));

        let flag: Arc<WakeFlag> = Arc::new(WakeFlag::default());
        let waker: Waker = Waker::from(flag.clone());
        let mut context: Context = Context::from_waker(&waker);
        let mut stopped: Pin<&mut _> = pin!(checkpoints.newer(1));
        assert!(stopped.as_mut().poll(&mut context).is_pending());
        assert!(!checkpoints.is_stopped());
        checkpoints.stop_newer();
        assert!(flag.is_woken() && checkpoints.is_stopped());
        assert_eq!(stopped.as_mut().poll(&mut context), Poll::Ready(false));
        assert!(!block_on(checkpoints.newer(7)));
    }
}

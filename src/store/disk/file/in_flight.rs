use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};

/// Tracks in-flight background operations on a [StdFile](crate::disk::StdFile) so sync and drop wait cleanly.
///
/// # Note
/// - The number of operations is an atomic, so a read starts and ends without the lock.
/// - The lock is taken by an operation that ends the last one, to wake the drains.
#[derive(Debug, Default)]
pub(crate) struct InFlight {
    ops: AtomicUsize,
    state: Mutex<InFlightState>,
    done: Condvar,
}

/// Active operations and waiters for an [InFlight] tracker.
#[derive(Debug, Default)]
struct InFlightState {
    active_truncates: usize,
    next_write: u64,
    active_writes: BTreeSet<u64>,
    next_waiter: u64,
    sync_waiters: BTreeMap<u64, (u64, Waker)>,
    truncate_waiters: BTreeMap<u64, Waker>,
    drain_waiters: BTreeMap<u64, Waker>,
}

/// Guard held by a background job until its syscall and file handle drop finish.
pub(crate) struct OpGuard {
    in_flight: Arc<InFlight>,
    ticket: Option<u64>,
    is_truncate: bool,
}

/// Pairs an open file handle with its [OpGuard] so the handle always drops first.
pub(crate) struct FileOp {
    pub(crate) file: Arc<File>,
    pub(crate) _guard: OpGuard,
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        let is_last: bool = self.in_flight.ops.fetch_sub(1, Ordering::AcqRel) == 1;
        if !is_last && self.ticket.is_none() && !self.is_truncate {
            return;
        }
        let wakers: Vec<Waker> = {
            let Ok(mut state) = self.in_flight.state.lock() else {
                return;
            };
            let mut wakers: Vec<Waker> = Vec::default();
            if let Some(ticket) = self.ticket {
                state.active_writes.remove(&ticket);
                let oldest: u64 = state.active_writes.first().copied().unwrap_or(u64::MAX);
                let ready: Vec<u64> = state
                    .sync_waiters
                    .iter()
                    .filter_map(|(&id, &(barrier, _))| (barrier <= oldest).then_some(id))
                    .collect();
                for id in ready {
                    if let Some((_, waker)) = state.sync_waiters.remove(&id) {
                        wakers.push(waker);
                    }
                }
            }
            if self.is_truncate {
                state.active_truncates -= 1;
                if state.active_truncates == 0 {
                    wakers.extend(state.truncate_waiters.values().cloned());
                    state.truncate_waiters.clear();
                }
            }
            if is_last {
                wakers.extend(state.drain_waiters.values().cloned());
                state.drain_waiters.clear();
            }
            wakers
        };
        if is_last {
            self.in_flight.done.notify_all();
        }
        for waker in wakers {
            let _ = catch_unwind(AssertUnwindSafe(|| waker.wake()));
        }
    }
}

/// Future that waits until every write before `barrier` finishes, removing itself on drop.
pub(crate) struct WaitWrites<'a> {
    in_flight: &'a InFlight,
    barrier: u64,
    waiter_id: Option<u64>,
}

impl Future for WaitWrites<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let mut state = self
            .in_flight
            .state
            .lock()
            .expect("in-flight lock poisoned");
        let oldest: u64 = state.active_writes.first().copied().unwrap_or(u64::MAX);
        if oldest >= self.barrier {
            if let Some(id) = self.waiter_id.take() {
                state.sync_waiters.remove(&id);
            }
            return Poll::Ready(());
        }
        match self.waiter_id {
            Some(id) => {
                state
                    .sync_waiters
                    .insert(id, (self.barrier, context.waker().clone()));
            }
            None => {
                let id: u64 = state.next_waiter;
                state.next_waiter += 1;
                state
                    .sync_waiters
                    .insert(id, (self.barrier, context.waker().clone()));
                self.waiter_id = Some(id);
            }
        }
        Poll::Pending
    }
}

impl Drop for WaitWrites<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.waiter_id.take()
            && let Ok(mut state) = self.in_flight.state.lock()
        {
            state.sync_waiters.remove(&id);
        }
    }
}

/// Future that waits asynchronously until all in-flight operations finish.
pub(crate) struct DrainOps<'a> {
    in_flight: &'a InFlight,
    waiter_id: Option<u64>,
}

impl Future for DrainOps<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let mut state = self
            .in_flight
            .state
            .lock()
            .expect("in-flight lock poisoned");
        if self.in_flight.ops.load(Ordering::Acquire) == 0 {
            if let Some(id) = self.waiter_id.take() {
                state.drain_waiters.remove(&id);
            }
            return Poll::Ready(());
        }
        match self.waiter_id {
            Some(id) => {
                state.drain_waiters.insert(id, context.waker().clone());
            }
            None => {
                let id: u64 = state.next_waiter;
                state.next_waiter += 1;
                state.drain_waiters.insert(id, context.waker().clone());
                self.waiter_id = Some(id);
            }
        }
        Poll::Pending
    }
}

impl Drop for DrainOps<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.waiter_id.take()
            && let Ok(mut state) = self.in_flight.state.lock()
        {
            state.drain_waiters.remove(&id);
        }
    }
}

/// Future that waits until no truncate is active, then registers a write atomically.
pub(crate) struct BeginWrite<'a> {
    in_flight: &'a Arc<InFlight>,
    waiter_id: Option<u64>,
}

impl Future for BeginWrite<'_> {
    type Output = OpGuard;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<OpGuard> {
        let mut state = self
            .in_flight
            .state
            .lock()
            .expect("in-flight lock poisoned");
        if state.active_truncates == 0 {
            if let Some(id) = self.waiter_id.take() {
                state.truncate_waiters.remove(&id);
            }
            self.in_flight.ops.fetch_add(1, Ordering::AcqRel);
            let ticket: u64 = state.next_write;
            state.next_write += 1;
            state.active_writes.insert(ticket);
            return Poll::Ready(OpGuard {
                in_flight: self.in_flight.clone(),
                ticket: Some(ticket),
                is_truncate: false,
            });
        }
        match self.waiter_id {
            Some(id) => {
                state.truncate_waiters.insert(id, context.waker().clone());
            }
            None => {
                let id: u64 = state.next_waiter;
                state.next_waiter += 1;
                state.truncate_waiters.insert(id, context.waker().clone());
                self.waiter_id = Some(id);
            }
        }
        Poll::Pending
    }
}

impl Drop for BeginWrite<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.waiter_id.take()
            && let Ok(mut state) = self.in_flight.state.lock()
        {
            state.truncate_waiters.remove(&id);
        }
    }
}

/// Future that waits for prior writes and active truncates, then registers a truncate atomically.
pub(crate) struct BeginTruncate<'a> {
    in_flight: &'a Arc<InFlight>,
    barrier: u64,
    sync_waiter_id: Option<u64>,
    truncate_waiter_id: Option<u64>,
}

impl Future for BeginTruncate<'_> {
    type Output = OpGuard;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<OpGuard> {
        let mut state = self
            .in_flight
            .state
            .lock()
            .expect("in-flight lock poisoned");
        let oldest: u64 = state.active_writes.first().copied().unwrap_or(u64::MAX);
        if oldest >= self.barrier && state.active_truncates == 0 {
            if let Some(id) = self.sync_waiter_id.take() {
                state.sync_waiters.remove(&id);
            }
            if let Some(id) = self.truncate_waiter_id.take() {
                state.truncate_waiters.remove(&id);
            }
            self.in_flight.ops.fetch_add(1, Ordering::AcqRel);
            state.active_truncates += 1;
            let ticket: u64 = state.next_write;
            state.next_write += 1;
            state.active_writes.insert(ticket);
            return Poll::Ready(OpGuard {
                in_flight: self.in_flight.clone(),
                ticket: Some(ticket),
                is_truncate: true,
            });
        }
        if oldest < self.barrier {
            match self.sync_waiter_id {
                Some(id) => {
                    state
                        .sync_waiters
                        .insert(id, (self.barrier, context.waker().clone()));
                }
                None => {
                    let id: u64 = state.next_waiter;
                    state.next_waiter += 1;
                    state
                        .sync_waiters
                        .insert(id, (self.barrier, context.waker().clone()));
                    self.sync_waiter_id = Some(id);
                }
            }
        }
        if state.active_truncates > 0 {
            match self.truncate_waiter_id {
                Some(id) => {
                    state.truncate_waiters.insert(id, context.waker().clone());
                }
                None => {
                    let id: u64 = state.next_waiter;
                    state.next_waiter += 1;
                    state.truncate_waiters.insert(id, context.waker().clone());
                    self.truncate_waiter_id = Some(id);
                }
            }
        }
        Poll::Pending
    }
}

impl Drop for BeginTruncate<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.in_flight.state.lock() {
            if let Some(id) = self.sync_waiter_id.take() {
                state.sync_waiters.remove(&id);
            }
            if let Some(id) = self.truncate_waiter_id.take() {
                state.truncate_waiters.remove(&id);
            }
        }
    }
}

impl InFlight {
    //! Operations

    /// Registers a non-mutating operation (read, metadata, or sync).
    pub(crate) fn start_op(self: &Arc<Self>) -> OpGuard {
        self.ops.fetch_add(1, Ordering::AcqRel);
        OpGuard {
            in_flight: self.clone(),
            ticket: None,
            is_truncate: false,
        }
    }

    /// Registers a mutating operation (write or truncate) with a monotonic ticket.
    #[cfg(test)]
    pub(crate) fn start_write(self: &Arc<Self>) -> OpGuard {
        let mut state = self.state.lock().expect("in-flight lock poisoned");
        self.ops.fetch_add(1, Ordering::AcqRel);
        let ticket: u64 = state.next_write;
        state.next_write += 1;
        state.active_writes.insert(ticket);
        OpGuard {
            in_flight: self.clone(),
            ticket: Some(ticket),
            is_truncate: false,
        }
    }

    /// Waits for any active truncate, then registers a write atomically.
    pub(crate) fn begin_write(self: &Arc<Self>) -> BeginWrite<'_> {
        BeginWrite {
            in_flight: self,
            waiter_id: None,
        }
    }

    /// Waits for prior writes and active truncates, then registers a truncate atomically.
    pub(crate) fn begin_truncate(self: &Arc<Self>) -> BeginTruncate<'_> {
        BeginTruncate {
            in_flight: self,
            barrier: self.write_barrier(),
            sync_waiter_id: None,
            truncate_waiter_id: None,
        }
    }

    /// Captures a barrier after every write or truncate submitted so far.
    pub(crate) fn write_barrier(&self) -> u64 {
        self.state
            .lock()
            .expect("in-flight lock poisoned")
            .next_write
    }

    /// Waits asynchronously until every write or truncate before `barrier` has finished.
    pub(crate) fn wait_writes_before(&self, barrier: u64) -> WaitWrites<'_> {
        WaitWrites {
            in_flight: self,
            barrier,
            waiter_id: None,
        }
    }

    /// Waits asynchronously until every in-flight operation on this file has finished.
    pub(crate) fn drain(&self) -> DrainOps<'_> {
        DrainOps {
            in_flight: self,
            waiter_id: None,
        }
    }

    /// Blocks until every in-flight operation on this file has dropped its file handle.
    pub(crate) fn wait_all(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        while self.ops.load(Ordering::Acquire) > 0 {
            let Ok(guard) = self.done.wait(state) else {
                return;
            };
            state = guard;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::suite::WakeFlag;
    use std::pin::pin;

    #[test]
    fn sync_waiters_are_deduplicated_and_removed_on_cancel() {
        let in_flight: Arc<InFlight> = Arc::default();
        let guard: OpGuard = in_flight.start_write();
        let barrier: u64 = in_flight.write_barrier();
        {
            let mut wait = pin!(in_flight.wait_writes_before(barrier));
            let flag: Arc<WakeFlag> = Arc::default();
            let waker: Waker = Waker::from(flag.clone());
            let mut context: Context = Context::from_waker(&waker);
            assert!(wait.as_mut().poll(&mut context).is_pending());
            assert!(wait.as_mut().poll(&mut context).is_pending());
            assert!(wait.as_mut().poll(&mut context).is_pending());
            assert_eq!(in_flight.state.lock().unwrap().sync_waiters.len(), 1);
        }
        assert_eq!(in_flight.state.lock().unwrap().sync_waiters.len(), 0);
        drop(guard);
    }

    #[test]
    fn drain_wakes_when_in_flight_ops_finish() {
        let in_flight: Arc<InFlight> = Arc::default();
        let guard: OpGuard = in_flight.start_op();
        let flag: Arc<WakeFlag> = Arc::default();
        let waker: Waker = Waker::from(flag.clone());
        let mut context: Context = Context::from_waker(&waker);
        let mut drain = pin!(in_flight.drain());
        assert!(drain.as_mut().poll(&mut context).is_pending());
        assert!(!flag.is_woken());
        drop(guard);
        assert!(flag.is_woken());
        assert_eq!(drain.as_mut().poll(&mut context), Poll::Ready(()));
    }

    #[test]
    fn truncate_and_write_serialize_through_in_flight() {
        let in_flight: Arc<InFlight> = Arc::default();
        let write_guard: OpGuard = in_flight.start_write();
        let flag: Arc<WakeFlag> = Arc::default();
        let waker: Waker = Waker::from(flag.clone());
        let mut context: Context = Context::from_waker(&waker);
        let mut truncate = pin!(in_flight.begin_truncate());
        assert!(truncate.as_mut().poll(&mut context).is_pending());
        drop(write_guard);
        assert!(flag.is_woken());
        let Poll::Ready(truncate_guard) = truncate.as_mut().poll(&mut context) else {
            panic!("truncate must start once prior write completes");
        };
        let write_flag: Arc<WakeFlag> = Arc::default();
        let write_waker: Waker = Waker::from(write_flag.clone());
        let mut write_context: Context = Context::from_waker(&write_waker);
        let mut next_write = pin!(in_flight.begin_write());
        assert!(next_write.as_mut().poll(&mut write_context).is_pending());
        drop(truncate_guard);
        assert!(write_flag.is_woken());
        assert!(matches!(
            next_write.as_mut().poll(&mut write_context),
            Poll::Ready(_)
        ));
    }
}

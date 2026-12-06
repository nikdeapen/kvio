use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

/// Runs the `future` to completion on this thread.
///
/// # Note
/// - The thread parks while the future is pending, until its waker is called.
/// - The future is polled again only after a call of its waker.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future: Pin<&mut F> = pin!(future);
    let thread_waker: Arc<ThreadWaker> = Arc::new(ThreadWaker {
        thread: thread::current(),
        woken: AtomicBool::new(false),
    });
    let waker: Waker = Waker::from(thread_waker.clone());
    let mut context: Context = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread_waker.park(),
        }
    }
}

/// Wakes a thread that is parked in [block_on].
///
/// # Note
/// - A call is noted apart from the unpark of the thread, and kept until the next park.
/// - A wait for a lock in a poll can take the unpark, so the unpark alone would lose the call.
struct ThreadWaker {
    thread: Thread,
    woken: AtomicBool,
}

impl ThreadWaker {
    //! Park

    /// Parks the thread until the waker is called, or not at all if it was since the last park.
    ///
    /// # Note
    /// - Call it on the thread of the waker.
    fn park(&self) {
        debug_assert_eq!(thread::current().id(), self.thread.id());

        while !self.woken.swap(false, Ordering::Acquire) {
            thread::park();
        }
    }
}

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;
    use std::sync::atomic::AtomicU32;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread::JoinHandle;
    use std::time::Duration;

    #[test]
    fn ready() {
        assert_eq!(block_on(async { 7 }), 7);
    }

    #[test]
    fn pending_then_ready() {
        let mut polled: bool = false;
        let output: u32 = block_on(poll_fn(|context| {
            if polled {
                return Poll::Ready(7);
            }
            polled = true;
            context.waker().wake_by_ref();
            Poll::Pending
        }));
        assert_eq!(output, 7);
    }

    #[test]
    fn woken_by_another_thread() {
        let (sender, receiver): (Sender<Waker>, Receiver<Waker>) = mpsc::channel();
        let waking: JoinHandle<()> = thread::spawn(move || {
            receiver.recv().unwrap().wake();
        });
        let mut sender: Option<Sender<Waker>> = Some(sender);
        let output: u32 = block_on(poll_fn(|context| match sender.take() {
            Some(sender) => {
                sender.send(context.waker().clone()).unwrap();
                Poll::Pending
            }
            None => Poll::Ready(7),
        }));
        assert_eq!(output, 7);
        waking.join().unwrap();
    }

    /// Checks that a wake is kept when the poll that it comes in takes the unpark of the thread.
    ///
    /// # Note
    /// - A wait for a lock does that when the wake comes while the thread waits.
    #[test]
    fn woken_in_a_poll_that_takes_the_unpark() {
        let mut polled: bool = false;
        let output: u32 = block_on(poll_fn(|context| {
            if polled {
                return Poll::Ready(7);
            }
            polled = true;
            context.waker().wake_by_ref();
            thread::park();
            Poll::Pending
        }));
        assert_eq!(output, 7);
    }

    /// Checks that the future is polled once for each wake, and not for an unpark of the thread.
    ///
    /// # Note
    /// - Each wake comes a while after the poll that asks for it, so any other poll is counted.
    #[test]
    fn polled_once_for_each_wake() {
        let wakes: Arc<AtomicU32> = Arc::default();
        let (sender, receiver): (Sender<Waker>, Receiver<Waker>) = mpsc::channel();
        let waking: JoinHandle<()> = thread::spawn({
            let wakes: Arc<AtomicU32> = wakes.clone();
            move || {
                for waker in receiver {
                    thread::sleep(Duration::from_millis(20));
                    wakes.fetch_add(1, Ordering::Relaxed);
                    waker.wake();
                }
            }
        });
        let (mut polls, mut asked): (u32, u32) = (0, 0);
        block_on(poll_fn(|context| {
            polls += 1;
            let woken: u32 = wakes.load(Ordering::Relaxed);
            if woken == 2 {
                return Poll::Ready(());
            }
            if asked == woken {
                asked += 1;
                sender.send(context.waker().clone()).unwrap();
            }
            thread::current().unpark();
            Poll::Pending
        }));
        assert_eq!(polls, 3);
        drop(sender);
        waking.join().unwrap();
    }
}

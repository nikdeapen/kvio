use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

/// Runs the `future` to completion on this thread.
///
/// # Note
/// - The thread parks while the future is pending, until its waker is called.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future: Pin<&mut F> = pin!(future);
    let waker: Waker = Waker::from(Arc::new(ThreadWaker {
        thread: thread::current(),
    }));
    let mut context: Context = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

/// Wakes a thread that is parked in [block_on].
struct ThreadWaker {
    thread: Thread,
}

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.thread.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.thread.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread::JoinHandle;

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
}

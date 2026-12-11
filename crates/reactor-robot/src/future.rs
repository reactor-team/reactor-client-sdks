//! What a network call of the Robot SDK returns: a [`RobotFuture`], to await
//! or to block on.
//!
//! One rule for every call that goes over the network: it returns a future
//! that is both awaitable and blocking, so there is no `_blocking` or
//! `_async` twin of any call. Async code awaits it; other code calls
//! [`RobotFuture::result`] with a timeout. Either way [`RobotFuture::done`]
//! tells whether it finished, and [`RobotFuture::cancel`] stops the work.
//!
//! Like every Rust future, a `RobotFuture` does nothing until it is driven:
//! awaited, blocked on with [`RobotFuture::result`], or spawned on an
//! executor. Its work holds what it needs on its own, so the future may move
//! to another thread or task, and its [`CancelToken`] may be kept elsewhere
//! to cancel it from there.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use futures::task::AtomicWaker;

/// Why a [`RobotFuture`] gave no value of its own.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FutureError {
    /// [`RobotFuture::cancel`] stopped the work before it finished.
    #[error("cancelled")]
    Cancelled,
    /// [`RobotFuture::result`] waited for its whole timeout and the work had
    /// not finished. The work goes on: wait again, or cancel it.
    #[error("not done within {0:?}")]
    TimedOut(Duration),
    /// The outcome was already handed out, by an earlier
    /// [`RobotFuture::result`] or await: a future gives it once.
    #[error("the outcome was already taken")]
    Taken,
}

/// Cancels the work of a [`RobotFuture`], from wherever it is kept.
///
/// Cloned freely; every clone cancels the same work. The work watches it
/// with [`CancelToken::cancelled`] and stops at its next await, cleaning up
/// what it started.
#[derive(Clone, Default)]
pub struct CancelToken {
    signal: Arc<Signal>,
}

#[derive(Default)]
struct Signal {
    cancelled: AtomicBool,
    /// Whoever drives the work: the work itself is polled with the same
    /// waker, so one is enough.
    waker: AtomicWaker,
}

impl CancelToken {
    /// A token nothing cancelled yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels the work. Idempotent; a work that already finished keeps its
    /// outcome.
    pub fn cancel(&self) {
        self.signal.cancelled.store(true, Ordering::SeqCst);
        self.signal.waker.wake();
    }

    /// Whether [`CancelToken::cancel`] was called.
    pub fn is_cancelled(&self) -> bool {
        self.signal.cancelled.load(Ordering::SeqCst)
    }

    /// Resolves once the token is cancelled; at once if it already is.
    pub fn cancelled(&self) -> Cancelled {
        Cancelled {
            token: self.clone(),
        }
    }

    fn register(&self, waker: &Waker) {
        self.signal.waker.register(waker);
    }
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// The future of [`CancelToken::cancelled`].
#[derive(Debug)]
pub struct Cancelled {
    token: CancelToken,
}

impl Future for Cancelled {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.token.is_cancelled() {
            return Poll::Ready(());
        }
        self.token.register(cx.waker());
        // A cancel between the check and the registration woke nobody.
        if self.token.is_cancelled() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// The result of a network call: awaited, or blocked on with
/// [`RobotFuture::result`].
///
/// Awaiting it, or calling [`RobotFuture::result`], drives the work and
/// hands out its outcome once; a second attempt gets [`FutureError::Taken`].
/// Drive it from one place at a time. Dropping it before it finished drops
/// the work where it stands, without the cleanup [`RobotFuture::cancel`]
/// does: cancel it first.
pub struct RobotFuture<T, E> {
    token: CancelToken,
    state: Mutex<State<T, E>>,
}

enum State<T, E> {
    /// Never polled: cancelling it drops it unstarted.
    Unstarted(BoxFuture<'static, Result<T, E>>),
    /// Started, not finished; the work is driven on each poll.
    Running(BoxFuture<'static, Result<T, E>>),
    /// Finished, its outcome not handed out yet.
    Done(Result<T, E>),
    /// Finished, its outcome handed out.
    Taken,
}

impl<T, E> RobotFuture<T, E>
where
    E: From<FutureError>,
{
    /// A future of the work `make` returns, given the token that cancels it.
    ///
    /// The work is expected to watch the token, stop at its next await once
    /// it is cancelled, undo what it started, and return
    /// [`FutureError::Cancelled`]. A work cancelled before it was ever
    /// polled never starts.
    pub fn new<F>(make: impl FnOnce(CancelToken) -> F) -> Self
    where
        F: Future<Output = Result<T, E>> + Send + 'static,
    {
        let token = CancelToken::new();
        let work = Box::pin(make(token.clone()));
        Self {
            token,
            state: Mutex::new(State::Unstarted(work)),
        }
    }

    /// A future that is already done, with `outcome`.
    pub fn ready(outcome: Result<T, E>) -> Self {
        Self {
            token: CancelToken::new(),
            state: Mutex::new(State::Done(outcome)),
        }
    }

    /// Whether the work finished: with a value, an error, or cancelled.
    ///
    /// Only a future that is driven ever finishes; see the module's
    /// documentation.
    pub fn done(&self) -> bool {
        matches!(*self.state.lock().unwrap(), State::Done(_) | State::Taken)
    }

    /// Whether [`RobotFuture::cancel`] was called, before or after the work
    /// finished.
    pub fn cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Cancels the work, and returns whether it was still running.
    ///
    /// A work that was never polled is dropped at once, and the future is
    /// done with [`FutureError::Cancelled`]. One that was is told to stop,
    /// and finishes, with [`FutureError::Cancelled`] once it cleaned up, on
    /// whichever thread drives it. One that already finished keeps its
    /// outcome.
    pub fn cancel(&self) -> bool {
        let running = {
            let mut state = self.state.lock().unwrap();
            match *state {
                State::Unstarted(_) => {
                    *state = State::Done(Err(FutureError::Cancelled.into()));
                    true
                }
                State::Running(_) => true,
                State::Done(_) | State::Taken => false,
            }
        };
        self.token.cancel();
        running
    }

    /// The token that cancels this future's work, to keep where the future
    /// itself cannot go, such as when it is spawned.
    pub fn cancel_token(&self) -> CancelToken {
        self.token.clone()
    }

    /// Blocks the calling thread until the work finishes, driving it there,
    /// for at most `timeout` (`None`: for as long as it takes), and returns
    /// its outcome.
    ///
    /// Must not be called from an async task, which it would block. A work
    /// whose timers need a runtime (tokio's do) needs that runtime reachable
    /// from the calling thread, as `Handle::enter` makes it.
    ///
    /// # Errors
    ///
    /// The work's own error; [`FutureError::Cancelled`] once it was
    /// cancelled; [`FutureError::TimedOut`] when it did not finish within
    /// `timeout`, and it goes on, to be waited on again or cancelled;
    /// [`FutureError::Taken`] when its outcome was already handed out.
    pub fn result(&self, timeout: Option<Duration>) -> Result<T, E> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(outcome) = self.poll_shared(&mut cx) {
                return outcome;
            }
            match deadline {
                None => std::thread::park(),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        let waited = timeout.unwrap_or_default();
                        return Err(FutureError::TimedOut(waited).into());
                    }
                    std::thread::park_timeout(deadline - now);
                }
            }
        }
    }

    fn poll_shared(&self, cx: &mut Context<'_>) -> Poll<Result<T, E>> {
        let mut state = self.state.lock().unwrap();
        if let State::Unstarted(_) = &*state {
            match std::mem::replace(&mut *state, State::Taken) {
                State::Unstarted(work) => *state = State::Running(work),
                _ => unreachable!("matched just above"),
            }
        }
        if let State::Running(work) = &mut *state {
            self.token.register(cx.waker());
            let polled = work.as_mut().poll(cx);
            match polled {
                Poll::Ready(outcome) => *state = State::Done(outcome),
                Poll::Pending => return Poll::Pending,
            }
        }
        match std::mem::replace(&mut *state, State::Taken) {
            State::Done(outcome) => Poll::Ready(outcome),
            State::Taken => Poll::Ready(Err(FutureError::Taken.into())),
            State::Unstarted(_) | State::Running(_) => {
                unreachable!("a work not done returned above")
            }
        }
    }
}

impl<T, E> Future for RobotFuture<T, E>
where
    E: From<FutureError>,
{
    type Output = Result<T, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.poll_shared(cx)
    }
}

impl<T, E> fmt::Debug for RobotFuture<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match *self.state.lock().unwrap() {
            State::Unstarted(_) => "unstarted",
            State::Running(_) => "running",
            State::Done(_) => "done",
            State::Taken => "taken",
        };
        f.debug_struct("RobotFuture")
            .field("state", &state)
            .field("cancelled", &self.token.is_cancelled())
            .finish()
    }
}

/// Wakes a thread parked in [`RobotFuture::result`].
struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

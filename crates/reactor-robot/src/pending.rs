//! What [`Robot::send`](crate::Robot::send) returns: [`PendingActions`], the
//! actions the policy computes from that capture, to await or to block on.
//!
//! The model answers each step with the stamp of the capture the step
//! observed, so a capture's actions are the first `actions` message that
//! names its stamp. The stamp is all that identifies the answer: the model
//! sends nothing else to tell two captures apart, so captures sent with the
//! same stamp (a cloned capture, [`Capture::at`](crate::Capture::at) given
//! one twice, or two reads of a clock that did not move) all get the same
//! answer. A [`PendingActions`] waits for that message, as a
//! [`RobotFuture`] does for any network call: awaited, blocked on with
//! [`PendingActions::result`] and a timeout, or cancelled.
//!
//! Not every capture gets actions. In streamed mode a model takes the newest
//! observation each time it steps, so a capture it never took is answered by
//! none: once the actions of a newer capture arrive, the older one is told it
//! was skipped. A step whose policy failed answers with the failure; a chunk
//! of an episode other than the one running is never handed on, here as in
//! [`Robot::on_actions`](crate::Robot::on_actions); and a robot that
//! disconnects, or loses its session, ends every capture still waiting.
//!
//! In stepped mode a capture's step ends one way or another, and its capture
//! is told how even when no actions come of it: a step that worked and has no
//! actions ([`PendingError::NoActions`], not a failure), a result whose
//! actions were refused, and a request that was refused or whose result never
//! came each end the wait with an error of its own.
//!
//! Sending stays free of waiting: [`Robot::send`](crate::Robot::send) only
//! notes the capture's stamp, and a robot that never looks at what it
//! returns drops it, which stops the wait at once.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::channel::oneshot;
use futures::future::{select, Either};

use crate::actions::{Actions, ActionsError, ActionsFailed};
use crate::future::{CancelToken, FutureError, RobotFuture};

/// Why a [`PendingActions`] gave no actions.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PendingError {
    /// The policy failed on the step that observed the capture.
    #[error("the policy failed on step {} (capture {} us): {}", .0.step, .0.capture_time_us, .0.reason)]
    Failed(ActionsFailed),
    /// The model answered a newer capture before this one: in streamed mode
    /// it steps on the newest observation, so this capture gets no actions.
    #[error("capture {capture_time_us} us was skipped: the model answered capture {answered_capture_time_us} us first")]
    Skipped {
        /// The stamp of the capture that got no actions.
        capture_time_us: i64,
        /// The stamp of the newer capture the model answered.
        answered_capture_time_us: i64,
    },
    /// The model answered the capture in an episode other than the one
    /// running, and the chunk was dropped, as every such chunk is.
    #[error("the actions of capture {capture_time_us} us belong to episode {episode_id:?}, not the one running")]
    OtherEpisode {
        /// The stamp of the capture.
        capture_time_us: i64,
        /// The episode the chunk was computed in.
        episode_id: Option<u64>,
    },
    /// In stepped mode, the step requested with the capture worked and its
    /// result held no actions. Not a failure: a policy with nothing new to
    /// play answers so, as does a step whose episode ended before its chunk
    /// was sent.
    #[error("the step of capture {capture_time_us} us ended with no actions")]
    NoActions {
        /// The stamp of the capture.
        capture_time_us: i64,
    },
    /// In stepped mode, the result of the step requested with the capture
    /// held actions this robot refused, as it refuses a malformed `actions`
    /// message.
    #[error("the result of the step of capture {capture_time_us} us was refused: {error}")]
    InvalidResponse {
        /// The stamp of the capture.
        capture_time_us: i64,
        /// Why the actions were refused.
        error: ActionsError,
    },
    /// In stepped mode, the step request of the capture was refused, or its
    /// result never came.
    #[error("the step of capture {capture_time_us} us failed: {reason}")]
    RequestFailed {
        /// The stamp of the capture.
        capture_time_us: i64,
        /// Why the step failed.
        reason: String,
    },
    /// The robot disconnected, or lost its session, before the capture got
    /// an answer.
    #[error("the robot disconnected before the capture got actions")]
    Disconnected,
    /// The wait was cancelled, its outcome was already taken, or a wait on
    /// it timed out: see [`FutureError`].
    #[error(transparent)]
    Future(#[from] FutureError),
}

/// The actions the policy computes from one capture, as
/// [`Robot::send`](crate::Robot::send) returns them: awaited, or blocked on
/// with [`PendingActions::result`].
///
/// Gives the first [`Actions`] whose `capture_time_us` is the capture's, or
/// a [`PendingError`] telling why there are none. Captures are matched by
/// stamp, not by send: every capture still waiting with the same stamp gets
/// a clone of the first actions for it. Like every
/// [`RobotFuture`], it hands out its outcome once, and only resolves while
/// something drives it; unlike most, its answer is noted as it arrives, so
/// one that was never driven still finds it when it is. Dropping it, or
/// [`PendingActions::cancel`], stops the wait and frees what the robot kept
/// for it.
pub struct PendingActions {
    capture_time_us: i64,
    future: RobotFuture<Actions, PendingError>,
    registration: Option<(Weak<PendingCaptures>, u64)>,
}

impl PendingActions {
    /// The stamp of the capture whose actions this waits for.
    pub fn capture_time_us(&self) -> i64 {
        self.capture_time_us
    }

    /// Whether the wait finished: with actions, an error, or cancelled.
    pub fn done(&self) -> bool {
        self.future.done()
    }

    /// Whether [`PendingActions::cancel`] was called.
    pub fn cancelled(&self) -> bool {
        self.future.cancelled()
    }

    /// Stops waiting, and returns whether the wait was still on.
    ///
    /// The robot forgets the capture at once, so actions that answer it
    /// later reach [`Robot::on_actions`](crate::Robot::on_actions) only. The
    /// outcome is then [`FutureError::Cancelled`], unless the wait already
    /// finished, which keeps its outcome.
    pub fn cancel(&self) -> bool {
        if let Some((captures, id)) = &self.registration {
            if let Some(captures) = captures.upgrade() {
                if !captures.release(*id) {
                    // Answered already, even if never driven: the answer
                    // waits in the wait, which keeps it.
                    return false;
                }
            }
        }
        self.future.cancel()
    }

    /// The token that cancels the wait, to keep where this cannot go.
    /// Cancelling through it ends the wait like [`PendingActions::cancel`],
    /// once the wait is next driven.
    pub fn cancel_token(&self) -> CancelToken {
        self.future.cancel_token()
    }

    /// Blocks the calling thread until the capture's actions arrive, for at
    /// most `timeout` (`None`: for as long as it takes), and returns them.
    ///
    /// Must not be called from an async task, which it would block: await
    /// the `PendingActions` there.
    ///
    /// # Errors
    ///
    /// The [`PendingError`] telling why the capture got no actions;
    /// [`FutureError::TimedOut`] when none arrived within `timeout`, and the
    /// wait goes on, to be resumed or cancelled; [`FutureError::Cancelled`]
    /// once cancelled; [`FutureError::Taken`] when the outcome was already
    /// handed out.
    pub fn result(&self, timeout: Option<Duration>) -> Result<Actions, PendingError> {
        self.future.result(timeout)
    }
}

impl Future for PendingActions {
    type Output = Result<Actions, PendingError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.future).poll(cx)
    }
}

impl fmt::Debug for PendingActions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingActions")
            .field("capture_time_us", &self.capture_time_us)
            .field("future", &self.future)
            .finish()
    }
}

type Outcome = Result<Actions, PendingError>;

/// The captures of a robot still waiting for their actions, answered by the
/// thread that reads the policy's messages.
#[derive(Default)]
pub(crate) struct PendingCaptures {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    waiting: Vec<Waiting>,
}

struct Waiting {
    id: u64,
    capture_time_us: i64,
    answer: oneshot::Sender<Outcome>,
}

impl PendingCaptures {
    /// Notes a capture stamped `capture_time_us`, and returns what waits for
    /// its actions.
    pub(crate) fn register(self: &Arc<Self>, capture_time_us: i64) -> PendingActions {
        let (answer, answered) = oneshot::channel();
        let id = {
            let mut inner = self.inner.lock().unwrap();
            let id = inner.next_id;
            inner.next_id += 1;
            inner.waiting.push(Waiting {
                id,
                capture_time_us,
                answer,
            });
            id
        };
        let registration = Registration {
            captures: Arc::downgrade(self),
            id,
        };
        let future = RobotFuture::new(move |cancel| async move {
            // Held by the wait, so dropping it unanswered frees the capture.
            let _registration = registration;
            // The cancel comes first: a cancel also drops the answer.
            match select(cancel.cancelled(), answered).await {
                Either::Left(_) => Err(FutureError::Cancelled.into()),
                Either::Right((Ok(outcome), _)) => outcome,
                // The robot is gone, and its captures with it.
                Either::Right((Err(oneshot::Canceled), _)) => Err(PendingError::Disconnected),
            }
        });
        PendingActions {
            capture_time_us,
            future,
            registration: Some((Arc::downgrade(self), id)),
        }
    }

    /// How many captures still wait for their actions.
    pub(crate) fn waiting(&self) -> usize {
        self.inner.lock().unwrap().waiting.len()
    }

    /// Answers every capture stamped `actions.capture_time_us` with them,
    /// each with its own clone, and tells each older one it was skipped.
    pub(crate) fn answer(&self, actions: &Actions) {
        self.settle(actions.capture_time_us, || Ok(actions.clone()));
    }

    /// Tells every capture stamped `failed.capture_time_us` that its step
    /// failed, and each older one it was skipped.
    pub(crate) fn fail(&self, failed: &ActionsFailed) {
        self.settle(failed.capture_time_us, || {
            Err(PendingError::Failed(failed.clone()))
        });
    }

    /// Tells every capture stamped `actions.capture_time_us` that its chunk
    /// was dropped as one of another episode, and each older one it was
    /// skipped.
    pub(crate) fn drop_other_episode(&self, actions: &Actions) {
        let (capture_time_us, episode_id) = (actions.capture_time_us, actions.episode_id);
        self.settle(capture_time_us, || {
            Err(PendingError::OtherEpisode {
                capture_time_us,
                episode_id,
            })
        });
    }

    /// Ends every capture stamped `capture_time_us` with `error`, as the
    /// step requested with it ended without actions, and tells each older
    /// one it was skipped.
    pub fn end_without_actions(&self, capture_time_us: i64, error: PendingError) {
        self.settle(capture_time_us, || Err(error.clone()));
    }

    /// Ends every capture still waiting with [`PendingError::Disconnected`].
    pub(crate) fn disconnect(&self) {
        let waiting = std::mem::take(&mut self.inner.lock().unwrap().waiting);
        for capture in waiting {
            let _ = capture.answer.send(Err(PendingError::Disconnected));
        }
    }

    /// Ends every capture stamped `stamp` or before it: those stamped
    /// `stamp` with `outcome`, older ones as skipped.
    fn settle(&self, stamp: i64, outcome: impl Fn() -> Outcome) {
        let settled: Vec<Waiting> = {
            let mut inner = self.inner.lock().unwrap();
            let (settled, waiting) = std::mem::take(&mut inner.waiting)
                .into_iter()
                .partition(|w| w.capture_time_us <= stamp);
            inner.waiting = waiting;
            settled
        };
        for capture in settled {
            let answer = if capture.capture_time_us == stamp {
                outcome()
            } else {
                Err(PendingError::Skipped {
                    capture_time_us: capture.capture_time_us,
                    answered_capture_time_us: stamp,
                })
            };
            let _ = capture.answer.send(answer);
        }
    }

    /// Forgets the capture `id`; returns whether it was still waiting, that
    /// is, had not been answered yet.
    fn release(&self, id: u64) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let before = inner.waiting.len();
        inner.waiting.retain(|w| w.id != id);
        inner.waiting.len() != before
    }
}

/// Frees a capture's place among those waiting once its wait is dropped.
struct Registration {
    captures: Weak<PendingCaptures>,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(captures) = self.captures.upgrade() {
            captures.release(self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn actions(capture_time_us: i64, episode_id: Option<u64>) -> Actions {
        let mut data = json!({
            "step": 1,
            "capture_time_us": capture_time_us,
            "chunk": [[0.0]],
            "dt_ms": 20.0,
            "generate_ms": 1.0,
            "observation_age_ms": 1.0,
        });
        if let Some(id) = episode_id {
            data["episode_id"] = json!(id);
        }
        Actions::parse(&data).unwrap()
    }

    #[test]
    fn a_capture_gets_the_actions_with_its_stamp_and_an_older_one_is_skipped() {
        let captures = Arc::new(PendingCaptures::default());
        let older = captures.register(10);
        let this = captures.register(20);
        let newer = captures.register(30);
        captures.answer(&actions(20, None));

        assert_eq!(
            this.result(Some(Duration::ZERO)).unwrap().capture_time_us,
            20
        );
        assert_eq!(
            older.result(Some(Duration::ZERO)),
            Err(PendingError::Skipped {
                capture_time_us: 10,
                answered_capture_time_us: 20
            })
        );
        assert!(!newer.done());
        assert_eq!(captures.waiting(), 1);
    }

    #[test]
    fn captures_with_the_same_stamp_all_get_the_first_actions_for_it() {
        let captures = Arc::new(PendingCaptures::default());
        let first = captures.register(10);
        let second = captures.register(10);
        captures.answer(&actions(10, Some(1)));
        captures.answer(&actions(10, Some(2)));

        assert_eq!(first.result(Some(Duration::ZERO)), Ok(actions(10, Some(1))));
        assert_eq!(
            second.result(Some(Duration::ZERO)),
            Ok(actions(10, Some(1)))
        );
        assert_eq!(captures.waiting(), 0);
    }

    #[test]
    fn a_failed_step_or_another_episode_answers_with_why() {
        let captures = Arc::new(PendingCaptures::default());
        let failed = captures.register(10);
        let other = captures.register(20);
        let failure = ActionsFailed {
            step: 3,
            capture_time_us: 10,
            reason: "boom".into(),
        };
        captures.fail(&failure);
        captures.drop_other_episode(&actions(20, Some(4)));
        assert_eq!(
            failed.result(Some(Duration::ZERO)),
            Err(PendingError::Failed(failure))
        );
        assert_eq!(
            other.result(Some(Duration::ZERO)),
            Err(PendingError::OtherEpisode {
                capture_time_us: 20,
                episode_id: Some(4)
            })
        );
    }

    #[test]
    fn cancelling_or_dropping_frees_the_capture() {
        let captures = Arc::new(PendingCaptures::default());
        let cancelled = captures.register(10);
        let dropped = captures.register(20);
        assert_eq!(captures.waiting(), 2);
        assert!(cancelled.cancel());
        drop(dropped);
        assert_eq!(captures.waiting(), 0);
        assert_eq!(
            cancelled.result(Some(Duration::ZERO)),
            Err(PendingError::Future(FutureError::Cancelled))
        );
    }

    #[test]
    fn cancelling_a_wait_already_answered_keeps_the_answer() {
        let captures = Arc::new(PendingCaptures::default());
        let pending = captures.register(10);
        captures.answer(&actions(10, None));
        assert!(!pending.cancel(), "the wait had already finished");
        assert_eq!(pending.result(Some(Duration::ZERO)), Ok(actions(10, None)));
    }

    #[test]
    fn a_wait_ends_as_disconnected_when_the_robot_does_or_is_gone() {
        let captures = Arc::new(PendingCaptures::default());
        let first = captures.register(10);
        captures.disconnect();
        assert_eq!(
            first.result(Some(Duration::ZERO)),
            Err(PendingError::Disconnected)
        );
        let second = captures.register(20);
        drop(captures);
        assert_eq!(
            second.result(Some(Duration::ZERO)),
            Err(PendingError::Disconnected)
        );
    }
}

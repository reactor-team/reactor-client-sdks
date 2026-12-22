//! The episodes an operator follows, each with its actions: the stream
//! [`Operator::episodes`] hands them out through.
//!
//! The stream is fed on the thread of [`Operator::on_actions`], from the
//! queue that hands that callback the actions and the boundaries in the order
//! the model sent them, so the order of an episode's start, its actions and
//! its end is the model's by construction. The host takes what the stream
//! holds when it is ready: nothing it holds waits on a clock, and what it
//! holds is bounded.
//!
//! [`Operator::episodes`]: super::Operator::episodes
//! [`Operator::on_actions`]: super::Operator::on_actions

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::{Arc, Condvar, Mutex as SyncMutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use crate::episode::{Episode, EpisodeEnded, EpisodeMessage};
use crate::join::JoinedActions;

/// What a take from an [`OperatorEpisodes`] or an [`OperatorEpisode`] gives.
#[derive(Debug, Clone, PartialEq)]
pub enum Pulled<T> {
    /// The oldest item not taken yet.
    Item(T),
    /// Nothing yet: the wait ended at its timeout, and more may come.
    Pending,
    /// Nothing more will come: everything was taken, and the stream or the
    /// episode is closed.
    Ended,
}

impl<T> Pulled<T> {
    /// The same take, with `f` applied to its item.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Pulled<U> {
        match self {
            Pulled::Item(item) => Pulled::Item(f(item)),
            Pulled::Pending => Pulled::Pending,
            Pulled::Ended => Pulled::Ended,
        }
    }
}

/// The callback a stream calls when something changed that a take on the
/// stream, or on one of its episodes, may give: an episode handed over,
/// actions for one, an episode closed, the stream closed.
///
/// It runs on the thread that made the change, [`Operator::on_actions`]'s or
/// the one that closes, with no lock held, and must return quickly. It may
/// be called when there is nothing new to take.
///
/// [`Operator::on_actions`]: super::Operator::on_actions
pub type EpisodesWaker = Arc<dyn Fn() + Send + Sync + 'static>;

/// The episodes that start from the moment it was made, each with its
/// actions, as [`Operator::episodes`] hands them out.
///
/// * An episode is handed over when its start arrives: only the starts heard
///   after the stream was made.
/// * The actions of the episode running go to it, in the order they arrived.
///   Actions of an episode whose start the stream did not hear, such as those
///   of an episode that ran when it was made, are left out; so are actions of
///   the episode that arrive after its end.
/// * Each episode holds up to `maxsize` actions not taken yet, and drops the
///   oldest when one more arrives.
/// * The stream holds up to `maxsize` episodes not taken yet, too. When one
///   more starts, the oldest episode not taken yet is discarded with its
///   actions. Only the newest episode can still be running, so a discarded
///   episode is always one that closed: at its end, or at the start of the
///   next. The episode running and the episodes already taken are never
///   discarded.
/// * An episode closes at its end, with the [`EpisodeEnded`]; at the next
///   start, with no end; or when the stream or the operator closes, with no
///   end. Closing the stream detaches it: it hears nothing more.
///
/// Take the episodes with [`OperatorEpisodes::next`], and the actions of each
/// with [`OperatorEpisode::next`]. Dropping the stream closes it.
///
/// [`Operator::episodes`]: super::Operator::episodes
pub struct OperatorEpisodes {
    shared: Arc<StreamShared>,
    streams: Weak<EpisodeStreams>,
}

/// One episode, as [`OperatorEpisodes::next`] hands it over, with its
/// actions.
///
/// Take its actions with [`OperatorEpisode::next`], in the order they
/// arrived: the takes end once the episode closed, with the actions that
/// arrived before its end. Actions of the episode that arrive after its end
/// are left out. It holds up to the stream's `maxsize` actions not taken
/// yet, and drops the oldest when one more arrives. A clone is the same
/// episode.
#[derive(Clone)]
pub struct OperatorEpisode {
    shared: Arc<EpisodeShared>,
}

struct StreamShared {
    maxsize: usize,
    state: SyncMutex<StreamState>,
    ready: Condvar,
    waker: Option<EpisodesWaker>,
}

#[derive(Default)]
struct StreamState {
    /// The episodes handed over and not taken yet, oldest first.
    started: VecDeque<OperatorEpisode>,
    /// The episode running, as the stream heard it.
    current: Option<OperatorEpisode>,
    closed: bool,
}

struct EpisodeShared {
    episode: Episode,
    maxsize: usize,
    state: SyncMutex<EpisodeState>,
    ready: Condvar,
}

#[derive(Default)]
struct EpisodeState {
    actions: VecDeque<JoinedActions>,
    ended: Option<EpisodeEnded>,
    closed: bool,
}

/// The streams of one operator, fed by its actions callback's thread.
#[derive(Default)]
pub(super) struct EpisodeStreams {
    inner: SyncMutex<Registry>,
}

#[derive(Default)]
struct Registry {
    streams: Vec<Weak<StreamShared>>,
    /// Once the operator closed: a stream made then starts closed.
    closed: bool,
}

impl EpisodeStreams {
    /// A new stream, fed from now on.
    pub(super) fn open(
        self: &Arc<Self>,
        maxsize: NonZeroUsize,
        waker: Option<EpisodesWaker>,
    ) -> OperatorEpisodes {
        let shared = Arc::new(StreamShared {
            maxsize: maxsize.get(),
            state: SyncMutex::default(),
            ready: Condvar::new(),
            waker,
        });
        let mut registry = self.inner.lock().unwrap();
        if registry.closed {
            shared.state.lock().unwrap().closed = true;
        } else {
            registry.streams.retain(|s| s.strong_count() > 0);
            registry.streams.push(Arc::downgrade(&shared));
        }
        OperatorEpisodes {
            shared,
            streams: Arc::downgrade(self),
        }
    }

    /// The streams fed now.
    fn live(&self) -> Vec<Arc<StreamShared>> {
        let registry = self.inner.lock().unwrap();
        registry.streams.iter().filter_map(Weak::upgrade).collect()
    }

    /// Whether any stream is fed now, so a caller clones nothing for none.
    pub(super) fn any(&self) -> bool {
        self.inner
            .lock()
            .unwrap()
            .streams
            .iter()
            .any(|s| s.strong_count() > 0)
    }

    /// Feeds `boundary` to every stream.
    pub(super) fn boundary(&self, boundary: &EpisodeMessage) {
        for stream in self.live() {
            if stream.boundary(boundary) {
                stream.wake();
            }
        }
    }

    /// Feeds `actions` to every stream.
    pub(super) fn actions(&self, actions: &JoinedActions) {
        for stream in self.live() {
            if stream.put(actions) {
                stream.wake();
            }
        }
    }

    /// Closes every stream, and every stream made from now on: the operator
    /// closed.
    pub(super) fn close_all(&self) {
        let streams = {
            let mut registry = self.inner.lock().unwrap();
            registry.closed = true;
            std::mem::take(&mut registry.streams)
        };
        for stream in streams.iter().filter_map(Weak::upgrade) {
            stream.close(false);
        }
    }

    fn detach(&self, shared: &Arc<StreamShared>) {
        let mut registry = self.inner.lock().unwrap();
        registry
            .streams
            .retain(|s| s.strong_count() > 0 && !std::ptr::eq(s.as_ptr(), Arc::as_ptr(shared)));
    }
}

impl StreamShared {
    /// Hands `boundary` to the stream; whether anything changed.
    fn boundary(&self, boundary: &EpisodeMessage) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return false;
        }
        match boundary {
            EpisodeMessage::Started(episode) => {
                if let Some(current) = state.current.take() {
                    current.shared.end(None);
                }
                let started = OperatorEpisode {
                    shared: Arc::new(EpisodeShared {
                        episode: episode.clone(),
                        maxsize: self.maxsize,
                        state: SyncMutex::default(),
                        ready: Condvar::new(),
                    }),
                };
                state.current = Some(started.clone());
                // Bounded as an episode's actions are: the oldest episode not
                // taken yet makes room. It closed already, as the episode
                // running is the one just closed above or none.
                while state.started.len() >= self.maxsize {
                    if let Some(oldest) = state.started.pop_front() {
                        oldest.shared.discard();
                    }
                }
                state.started.push_back(started);
                self.ready.notify_all();
                true
            }
            EpisodeMessage::Ended(ended) => {
                let Some(current) = state.current.as_ref() else {
                    return false;
                };
                if current.shared.episode.id != ended.id {
                    return false;
                }
                current.shared.end(Some(ended.clone()));
                state.current = None;
                true
            }
        }
    }

    /// Hands `actions` to the episode running, if they are its; whether
    /// anything changed.
    fn put(&self, actions: &JoinedActions) -> bool {
        let state = self.state.lock().unwrap();
        match state.current.as_ref() {
            Some(current) if actions.actions.episode_id == Some(current.shared.episode.id) => {
                current.shared.put(actions.clone())
            }
            _ => false,
        }
    }

    /// Closes the stream: the episode running closes with no end. With
    /// `drop_started`, the episodes not taken yet are dropped too; otherwise
    /// they are still handed out.
    ///
    /// Closing a stream that is closed already wakes nobody: nothing changed
    /// that a take may give. So a waker that closes the stream is called at
    /// most once more, not once per close.
    fn close(&self, drop_started: bool) {
        {
            let mut state = self.state.lock().unwrap();
            if drop_started {
                state.started.clear();
            }
            if state.closed {
                return;
            }
            if let Some(current) = state.current.take() {
                current.shared.end(None);
            }
            state.closed = true;
            self.ready.notify_all();
        }
        self.wake();
    }

    fn wake(&self) {
        if let Some(waker) = &self.waker {
            waker();
        }
    }
}

impl EpisodeShared {
    /// Keeps `actions`, dropping the oldest past `maxsize`; whether it kept
    /// them.
    fn put(&self, actions: JoinedActions) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return false;
        }
        state.actions.push_back(actions);
        while state.actions.len() > self.maxsize {
            state.actions.pop_front();
        }
        self.ready.notify_all();
        true
    }

    /// Closes the episode, if it is not, and releases the actions it holds:
    /// nobody will take them, as nobody took the episode.
    fn discard(&self) {
        let mut state = self.state.lock().unwrap();
        state.actions.clear();
        state.closed = true;
        self.ready.notify_all();
    }

    /// Closes the episode, with `ended` when its end was heard.
    fn end(&self, ended: Option<EpisodeEnded>) {
        let mut state = self.state.lock().unwrap();
        state.ended = ended;
        state.closed = true;
        self.ready.notify_all();
    }
}

impl OperatorEpisodes {
    /// Takes the oldest episode handed over and not taken yet, waiting up to
    /// `timeout` for one (`None`: for as long as it takes; zero: only look).
    ///
    /// [`Pulled::Ended`] once the stream closed and every episode it handed
    /// over was taken; [`Pulled::Pending`] when the wait ended at its timeout.
    pub fn next(&self, timeout: Option<Duration>) -> Pulled<OperatorEpisode> {
        take(&self.shared.state, &self.shared.ready, timeout, |state| {
            if let Some(episode) = state.started.pop_front() {
                Some(Pulled::Item(episode))
            } else if state.closed {
                Some(Pulled::Ended)
            } else {
                None
            }
        })
    }

    /// Stops receiving episodes: the stream detaches, the episodes not taken
    /// yet are dropped, and the episode running closes with no end, so it
    /// receives no more actions; those it holds are still taken. Idempotent.
    pub fn close(&self) {
        if let Some(streams) = self.streams.upgrade() {
            streams.detach(&self.shared);
        }
        self.shared.close(true);
    }
}

impl Drop for OperatorEpisodes {
    fn drop(&mut self) {
        self.close();
    }
}

impl std::fmt::Debug for OperatorEpisodes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.shared.state.lock().unwrap();
        f.debug_struct("OperatorEpisodes")
            .field("maxsize", &self.shared.maxsize)
            .field("waiting", &state.started.len())
            .field("closed", &state.closed)
            .finish()
    }
}

impl OperatorEpisode {
    /// The episode, as the model announced its start.
    pub fn episode(&self) -> &Episode {
        &self.shared.episode
    }

    /// How it ended, once the model announced it; `None` until then, and
    /// when the operator or the stream closed, or the next episode started,
    /// before its end was heard.
    pub fn ended(&self) -> Option<EpisodeEnded> {
        self.shared.state.lock().unwrap().ended.clone()
    }

    /// Whether it closed: no actions arrive for it any more.
    pub fn closed(&self) -> bool {
        self.shared.state.lock().unwrap().closed
    }

    /// Takes the oldest actions of the episode not taken yet, waiting up to
    /// `timeout` for some (`None`: for as long as it takes; zero: only look).
    ///
    /// [`Pulled::Ended`] once the episode closed and every actions it held
    /// was taken; [`Pulled::Pending`] when the wait ended at its timeout.
    pub fn next(&self, timeout: Option<Duration>) -> Pulled<JoinedActions> {
        take(&self.shared.state, &self.shared.ready, timeout, |state| {
            if let Some(actions) = state.actions.pop_front() {
                Some(Pulled::Item(actions))
            } else if state.closed {
                Some(Pulled::Ended)
            } else {
                None
            }
        })
    }
}

impl std::fmt::Debug for OperatorEpisode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.shared.state.lock().unwrap();
        f.debug_struct("OperatorEpisode")
            .field("episode", &self.shared.episode)
            .field("ended", &state.ended)
            .field("waiting", &state.actions.len())
            .field("closed", &state.closed)
            .finish()
    }
}

/// What `look` takes out of the state behind `lock`, waiting on `ready` up
/// to `timeout` while it takes nothing.
fn take<S, T>(
    lock: &SyncMutex<S>,
    ready: &Condvar,
    timeout: Option<Duration>,
    mut look: impl FnMut(&mut S) -> Option<Pulled<T>>,
) -> Pulled<T> {
    let deadline = timeout.map(|t| Instant::now().checked_add(t));
    let mut state: MutexGuard<'_, S> = lock.lock().unwrap();
    loop {
        if let Some(pulled) = look(&mut state) {
            return pulled;
        }
        state = match deadline {
            None | Some(None) => ready.wait(state).unwrap(),
            Some(Some(deadline)) => {
                let now = Instant::now();
                if now >= deadline {
                    return Pulled::Pending;
                }
                ready.wait_timeout(state, deadline - now).unwrap().0
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::actions::PolicyMessage;

    fn streams() -> Arc<EpisodeStreams> {
        Arc::new(EpisodeStreams::default())
    }

    fn maxsize(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    fn started(id: u64) -> EpisodeMessage {
        EpisodeMessage::Started(Episode {
            id,
            task: Some(format!("task {id}")),
            seed: None,
            metadata: Default::default(),
        })
    }

    fn ended(id: u64, result: &str) -> EpisodeMessage {
        EpisodeMessage::Ended(EpisodeEnded {
            id,
            result: result.into(),
            reason: None,
            detail: None,
            steps: 3,
            duration_ms: 120.5,
        })
    }

    fn actions(step: u64, episode_id: u64) -> JoinedActions {
        let message = serde_json::json!({"type": "actions", "data": {
            "step": step, "capture_time_us": 1_000 + step, "episode_id": episode_id,
            "chunk": [[step as f64]], "dt_ms": 20.0, "names": null,
            "generate_ms": 1.0, "observation_age_ms": 2.0,
        }});
        let Some(Ok(PolicyMessage::Actions(actions))) = PolicyMessage::parse(&message) else {
            panic!("an actions message");
        };
        JoinedActions {
            actions,
            frames: Default::default(),
            missing: vec![],
        }
    }

    const NOW: Option<Duration> = Some(Duration::ZERO);

    /// Every episode the stream hands over, with the steps of its actions and
    /// its result, taking nothing before the stream ended.
    fn drain(stream: &OperatorEpisodes) -> Vec<(u64, Vec<u64>, Option<String>)> {
        let mut got = Vec::new();
        loop {
            match stream.next(NOW) {
                Pulled::Item(episode) => {
                    let mut steps = Vec::new();
                    while let Pulled::Item(a) = episode.next(NOW) {
                        steps.push(a.actions.step);
                    }
                    assert_eq!(episode.next(NOW), Pulled::Ended, "the episode is closed");
                    got.push((
                        episode.episode().id,
                        steps,
                        episode.ended().map(|e| e.result),
                    ));
                }
                Pulled::Ended => return got,
                Pulled::Pending => panic!("the stream is still open"),
            }
        }
    }

    #[test]
    fn each_episode_gets_its_own_actions_in_order_and_closes_at_its_end_or_the_next_start() {
        let streams = streams();
        let stream = streams.open(maxsize(8), None);
        // One of an episode that ran before the stream: left out.
        streams.actions(&actions(0, 1));
        streams.boundary(&started(2));
        streams.actions(&actions(1, 2));
        streams.actions(&actions(2, 2));
        streams.boundary(&ended(2, "success"));
        // Of episode 2, after its end: left out.
        streams.actions(&actions(3, 2));
        // An episode whose end the stream never hears: the next start closes
        // it without one.
        streams.boundary(&started(3));
        streams.actions(&actions(4, 3));
        streams.boundary(&started(4));
        streams.actions(&actions(5, 4));
        streams.close_all();

        assert_eq!(
            drain(&stream),
            [
                (2, vec![1, 2], Some("success".to_string())),
                (3, vec![4], None),
                (4, vec![5], None),
            ]
        );
    }

    #[test]
    fn an_end_of_another_episode_and_actions_of_another_are_left_out() {
        let streams = streams();
        let stream = streams.open(maxsize(8), None);
        streams.boundary(&started(1));
        streams.actions(&actions(0, 1));
        streams.actions(&actions(1, 9));
        streams.boundary(&ended(9, "failure"));
        streams.actions(&actions(2, 1));
        let Pulled::Item(episode) = stream.next(NOW) else {
            panic!("episode 1 was handed over");
        };
        assert!(!episode.closed(), "an end of episode 9 never closes 1");
        assert_eq!(episode.next(NOW).map_step(), Some(0));
        assert_eq!(episode.next(NOW).map_step(), Some(2));
        assert_eq!(episode.next(NOW), Pulled::Pending);
        assert!(stream.next(NOW).is_pending());
    }

    #[test]
    fn an_episode_holds_maxsize_actions_and_drops_the_oldest() {
        let streams = streams();
        let stream = streams.open(maxsize(2), None);
        streams.boundary(&started(1));
        for step in 0..5 {
            streams.actions(&actions(step, 1));
        }
        streams.boundary(&ended(1, "success"));
        assert_eq!(
            drain_open(&stream),
            [(1, vec![3, 4], Some("success".into()))]
        );
    }

    #[test]
    fn the_stream_holds_maxsize_episodes_not_taken_and_discards_the_oldest() {
        let streams = streams();
        let stream = streams.open(maxsize(2), None);
        streams.boundary(&started(1));
        streams.actions(&actions(0, 1));
        streams.boundary(&ended(1, "success"));
        streams.boundary(&started(2));
        streams.actions(&actions(1, 2));
        let Pulled::Item(taken) = stream.next(NOW) else {
            panic!("episode 2 was handed over");
        };
        assert_eq!(taken.episode().id, 1, "the oldest first");
        // Episode 2 waits, closed at the start of 3; 3 is running, then
        // closed at the start of 4, which discards 2: the oldest not taken.
        streams.boundary(&started(3));
        streams.actions(&actions(2, 3));
        streams.boundary(&started(4));
        streams.actions(&actions(3, 4));
        // 3 waits; 5 discards it, and 4 waits with 5, which runs.
        streams.boundary(&started(5));
        streams.actions(&actions(4, 5));

        // The episode taken before is untouched by the discards.
        assert_eq!(taken.next(NOW).map_step(), Some(0));
        assert_eq!(taken.next(NOW), Pulled::Ended);
        assert_eq!(
            drain_open(&stream),
            [(4, vec![3], None), (5, vec![4], None)],
            "4, closed by the start of 5, and 5, still running"
        );
    }

    #[test]
    fn a_discarded_episode_is_closed_and_releases_its_actions() {
        let streams = streams();
        let stream = streams.open(maxsize(1), None);
        streams.boundary(&started(1));
        streams.actions(&actions(0, 1));
        // Peek at episode 1 without taking it from the stream.
        let first = stream.shared.state.lock().unwrap().started[0].clone();
        streams.boundary(&started(2));
        assert!(first.closed());
        assert_eq!(first.next(NOW), Pulled::Ended, "its actions were released");
        let Pulled::Item(second) = stream.next(NOW) else {
            panic!("episode 2 is the one left");
        };
        assert_eq!(second.episode().id, 2);
        assert!(!second.closed(), "the episode running is never discarded");
        assert!(stream.next(NOW).is_pending());
    }

    #[test]
    fn closing_a_closed_stream_wakes_nobody() {
        let streams = streams();
        let woken = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&woken);
        let stream = streams.open(
            maxsize(8),
            Some(Arc::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            })),
        );
        stream.close();
        assert_eq!(woken.load(Ordering::SeqCst), 1);
        stream.close();
        streams.close_all();
        drop(stream);
        assert_eq!(
            woken.load(Ordering::SeqCst),
            1,
            "only the first close changed anything"
        );
    }

    #[test]
    fn a_closed_operator_closes_the_running_episode_and_keeps_what_was_handed_over() {
        let streams = streams();
        let stream = streams.open(maxsize(8), None);
        streams.boundary(&started(1));
        streams.actions(&actions(0, 1));
        streams.actions(&actions(1, 1));
        streams.boundary(&ended(1, "success"));
        streams.boundary(&started(2));
        streams.actions(&actions(2, 2));
        streams.close_all();
        // Nothing reaches it once closed.
        streams.boundary(&started(3));
        streams.actions(&actions(3, 2));
        assert_eq!(
            drain(&stream),
            [(1, vec![0, 1], Some("success".into())), (2, vec![2], None)]
        );
        // A stream made after the operator closed starts closed.
        assert_eq!(streams.open(maxsize(1), None).next(NOW), Pulled::Ended);
    }

    #[test]
    fn closing_the_stream_detaches_it_drops_what_waits_and_closes_the_running_episode() {
        let streams = streams();
        let stream = streams.open(maxsize(8), None);
        let other = streams.open(maxsize(8), None);
        streams.boundary(&started(1));
        let Pulled::Item(taken) = stream.next(NOW) else {
            panic!("episode 1 was handed over");
        };
        streams.actions(&actions(0, 1));
        streams.boundary(&started(2));
        stream.close();
        streams.actions(&actions(1, 2));
        streams.boundary(&started(3));

        assert_eq!(
            stream.next(NOW),
            Pulled::Ended,
            "episode 2 waited, and was dropped"
        );
        assert_eq!(taken.next(NOW).map_step(), Some(0));
        assert_eq!(taken.next(NOW), Pulled::Ended);
        assert_eq!(streams.live().len(), 1, "the closed stream is detached");
        // The other stream heard everything.
        streams.close_all();
        assert_eq!(
            drain(&other),
            [(1, vec![0], None), (2, vec![1], None), (3, vec![], None)]
        );
    }

    #[test]
    fn only_starts_heard_after_the_stream_was_made_are_handed_over() {
        let streams = streams();
        streams.boundary(&started(1));
        let stream = streams.open(maxsize(8), None);
        streams.actions(&actions(0, 1));
        streams.boundary(&ended(1, "success"));
        assert_eq!(stream.next(NOW), Pulled::Pending);
        drop(stream);
        assert!(!streams.any(), "a dropped stream is no longer fed");
    }

    #[test]
    fn the_waker_is_called_for_each_change_and_a_wait_ends_with_it() {
        let streams = streams();
        let woken = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&woken);
        let stream = streams.open(
            maxsize(8),
            Some(Arc::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            })),
        );
        streams.actions(&actions(0, 1)); // left out: no change
        assert_eq!(woken.load(Ordering::SeqCst), 0);
        streams.boundary(&started(1));
        streams.actions(&actions(1, 1));
        streams.boundary(&ended(1, "success"));
        assert_eq!(woken.load(Ordering::SeqCst), 3);

        // A wait for the next episode ends when it is handed over, not at a
        // timeout.
        let feeder = {
            let streams = Arc::clone(&streams);
            std::thread::spawn(move || streams.boundary(&started(2)))
        };
        let Pulled::Item(_) = stream.next(NOW) else {
            panic!("episode 1");
        };
        let Pulled::Item(second) = stream.next(Some(Duration::from_secs(5))) else {
            panic!("episode 2 ends the wait");
        };
        feeder.join().unwrap();
        assert_eq!(second.episode().id, 2);
        stream.close();
        assert_eq!(
            woken.load(Ordering::SeqCst),
            5,
            "the start of 2, and the close"
        );
    }

    /// As [`drain`], for a stream that is still open: stops at the first
    /// [`Pulled::Pending`].
    fn drain_open(stream: &OperatorEpisodes) -> Vec<(u64, Vec<u64>, Option<String>)> {
        let mut got = Vec::new();
        while let Pulled::Item(episode) = stream.next(NOW) {
            let mut steps = Vec::new();
            while let Pulled::Item(a) = episode.next(NOW) {
                steps.push(a.actions.step);
            }
            got.push((
                episode.episode().id,
                steps,
                episode.ended().map(|e| e.result),
            ));
        }
        got
    }

    impl Pulled<JoinedActions> {
        fn map_step(self) -> Option<u64> {
            match self.map(|a| a.actions.step) {
                Pulled::Item(step) => Some(step),
                _ => None,
            }
        }
    }

    impl<T> Pulled<T> {
        fn is_pending(&self) -> bool {
            matches!(self, Pulled::Pending)
        }
    }

    impl PartialEq for OperatorEpisode {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.shared, &other.shared)
        }
    }
}

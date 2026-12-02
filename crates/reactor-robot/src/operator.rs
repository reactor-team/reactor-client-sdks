//! The operator's side of a session: join a robot's running session and
//! watch what the model shows.
//!
//! An operator does not start a session. It joins one a [`Robot`](crate::Robot)
//! started, by its id, and watches some of the model's outputs. The runtime
//! starts every output paused, and the operator resumes only those it watches,
//! so it never pays for media it did not ask for.
//!
//! A model shows each camera it reads on an output of its own, the camera's
//! view, named `<camera>_view`. An operator names cameras by the robot's names
//! for them: watching `scene` resumes `scene_view`.

use std::sync::Arc;

use futures::lock::Mutex;
use reactor_core::error::CoreError;
use reactor_core::protocol::session::{TrackCapability, TrackDirection, TrackKind};
use reactor_core::reactor::{ConnectOptions, Reactor, ReactorDeps, ReactorOptions};
use reactor_core::state::ReactorStatus;

/// The suffix of the output on which a model shows one of its cameras.
pub const VIEW_SUFFIX: &str = "_view";

/// The output on which a model shows `camera`: `<camera>_view`.
pub fn view_of(camera: &str) -> String {
    format!("{camera}{VIEW_SUFFIX}")
}

/// Why an [`Operator`] did not connect, or did not watch.
#[derive(Debug, thiserror::Error)]
pub enum OperatorError {
    /// The core client failed: the session, the transport, or a pause or
    /// resume on the control channel.
    #[error(transparent)]
    Core(#[from] CoreError),
    /// [`Operator::watch`] before [`Operator::connect`] succeeded, or once the
    /// session is no longer ready.
    #[error("the operator is not connected")]
    NotConnected,
    /// A name given to [`Operator::watch`] is neither a camera of the model
    /// with a view nor one of its outputs.
    #[error(
        "the model has no camera with a view and no output {name:?}; \
         its cameras with a view are {cameras:?} and its outputs {outputs:?}"
    )]
    UnknownTrack {
        /// The name that was asked for.
        name: String,
        /// The model's cameras that have a view.
        cameras: Vec<String>,
        /// The model's outputs.
        outputs: Vec<String>,
    },
}

/// The configuration of an [`Operator`].
///
/// Built with [`OperatorConfig::new`], then adjusted with the `with_*`
/// methods. The token that authorizes joining the session is the host's
/// [`ReactorDeps::auth`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorConfig {
    /// Base URL of the coordinator, or of a local runtime when `local` is set.
    pub api_url: String,
    /// The running session to join.
    pub session_id: String,
    /// Talk to a local runtime's HTTP API instead of the coordinator.
    pub local: bool,
}

impl OperatorConfig {
    /// An operator of the session `session_id`, through the coordinator at
    /// `api_url`.
    pub fn new(api_url: impl Into<String>, session_id: impl Into<String>) -> Self {
        Self {
            api_url: api_url.into(),
            session_id: session_id.into(),
            local: false,
        }
    }

    /// Talks to a local runtime (`true`) or to the coordinator (`false`).
    pub fn with_local(mut self, local: bool) -> Self {
        self.local = local;
        self
    }

    /// The options of the core client behind the operator.
    ///
    /// An operator joins a session and never creates one, so the model's name
    /// is never asked for. It resumes only what it watches, so
    /// `auto_resume_tracks` is off.
    pub(crate) fn reactor_options(&self) -> ReactorOptions {
        let mut options = ReactorOptions::new(&self.api_url, "");
        options.auto_resume_tracks = false;
        options.local = self.local;
        options
    }
}

/// An operator joined to a robot's session.
///
/// Created with [`Operator::new`] on the host's transport, then connected with
/// [`Operator::connect`]. The host feeds its transport's events to
/// [`Operator::reactor`], as with any core client, from before `connect` until
/// after [`Operator::disconnect`].
pub struct Operator {
    reactor: Arc<Reactor>,
    config: OperatorConfig,
    /// The outputs resumed by the last [`Operator::watch`], in the order the
    /// model declares them. Held across a whole watch, so two never interleave.
    watched: Mutex<Vec<String>>,
}

impl Operator {
    /// An operator that is not connected yet.
    pub fn new(deps: ReactorDeps, config: OperatorConfig) -> Self {
        let reactor = Arc::new(Reactor::new(deps, config.reactor_options()));
        Self {
            reactor,
            config,
            watched: Mutex::new(Vec::new()),
        }
    }

    /// The core client behind this operator, for the host to wire its
    /// transport to and to follow its events.
    pub fn reactor(&self) -> &Arc<Reactor> {
        &self.reactor
    }

    /// The configuration this operator was created with.
    pub fn config(&self) -> &OperatorConfig {
        &self.config
    }

    /// The session this operator is connected to, if any.
    pub fn session_id(&self) -> Option<String> {
        self.reactor.session_id()
    }

    /// Joins [`OperatorConfig::session_id`] and waits until it is ready.
    ///
    /// Nothing is watched yet: every output stays paused, so no media reaches
    /// the operator until [`Operator::watch`].
    ///
    /// # Errors
    ///
    /// [`OperatorError::Core`] when the session is not found or not running,
    /// or the transport fails. The operator is then disconnected again.
    pub async fn connect(&self) -> Result<(), OperatorError> {
        self.watched.lock().await.clear();
        self.reactor
            .connect(ConnectOptions {
                session_id: Some(self.config.session_id.clone()),
                auto_resume_tracks: Some(false),
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    /// Watches exactly the tracks `names`, and returns the outputs that are
    /// now resumed, in the order the model declares them.
    ///
    /// A name of one of the model's cameras watches its view,
    /// `<camera>_view`; any other name must be one of the model's outputs, and
    /// watches it. Every output the result does not list is paused, including
    /// those an earlier call watched; an empty `names` pauses everything.
    /// Outputs already in the state asked for are left alone.
    ///
    /// # Errors
    ///
    /// [`OperatorError::NotConnected`] before [`Operator::connect`] succeeds or
    /// once the session is no longer ready, and [`OperatorError::UnknownTrack`]
    /// for a name that is neither a camera with a view nor an output; either
    /// way no track changed. [`OperatorError::Core`] when a pause or a resume
    /// failed; the tracks before it changed, and [`Operator::watched`] says
    /// which are resumed.
    pub async fn watch<I, S>(&self, names: I) -> Result<Vec<String>, OperatorError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let names: Vec<String> = names.into_iter().map(|n| n.as_ref().to_string()).collect();
        let mut watched = self.watched.lock().await;
        if self.reactor.status() != ReactorStatus::Ready {
            return Err(OperatorError::NotConnected);
        }
        let wanted = resolve_watch(&self.reactor.tracks(), &names)?;
        for name in watched.clone() {
            if !wanted.contains(&name) {
                self.reactor.pause_track(&name).await?;
                watched.retain(|w| *w != name);
            }
        }
        for name in &wanted {
            if !watched.contains(name) {
                self.reactor.resume_track(name).await?;
                watched.push(name.clone());
            }
        }
        *watched = wanted.clone();
        Ok(wanted)
    }

    /// The outputs this operator resumed, in the order the model declares
    /// them. Empty until [`Operator::watch`], and after a new connect.
    pub async fn watched(&self) -> Vec<String> {
        self.watched.lock().await.clone()
    }

    /// Leaves the session. The session goes on: the robot that started it
    /// ends it.
    pub async fn disconnect(&self) {
        self.watched.lock().await.clear();
        let _ = self.reactor.disconnect(false).await;
    }
}

/// The outputs to resume for `names`, in the order `tracks` declares them:
/// the view of each camera, and each output named as such.
fn resolve_watch(
    tracks: &[TrackCapability],
    names: &[String],
) -> Result<Vec<String>, OperatorError> {
    let outputs: Vec<&TrackCapability> = tracks
        .iter()
        .filter(|t| t.direction == TrackDirection::Recvonly)
        .collect();
    let is_output = |name: &str| outputs.iter().any(|t| t.name == name);
    let cameras_with_view = || -> Vec<String> {
        tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Video && t.direction == TrackDirection::Sendonly)
            .map(|t| t.name.clone())
            .filter(|c| is_output(&view_of(c)))
            .collect()
    };
    let mut wanted = Vec::with_capacity(names.len());
    for name in names {
        let is_camera = tracks.iter().any(|t| {
            t.name == *name && t.kind == TrackKind::Video && t.direction == TrackDirection::Sendonly
        });
        let output = if is_camera {
            view_of(name)
        } else {
            name.clone()
        };
        if !is_output(&output) {
            return Err(OperatorError::UnknownTrack {
                name: name.clone(),
                cameras: cameras_with_view(),
                outputs: outputs.iter().map(|t| t.name.clone()).collect(),
            });
        }
        wanted.push(output);
    }
    Ok(outputs
        .iter()
        .map(|t| t.name.clone())
        .filter(|name| wanted.contains(name))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(name: &str, kind: TrackKind, direction: TrackDirection) -> TrackCapability {
        TrackCapability {
            name: name.into(),
            kind,
            direction,
        }
    }

    /// Two cameras, of which only `scene` has a view, and two other outputs.
    fn contract() -> Vec<TrackCapability> {
        vec![
            track("scene", TrackKind::Video, TrackDirection::Sendonly),
            track("wrist", TrackKind::Video, TrackDirection::Sendonly),
            track("mic", TrackKind::Audio, TrackDirection::Sendonly),
            track("main_video", TrackKind::Video, TrackDirection::Recvonly),
            track("scene_view", TrackKind::Video, TrackDirection::Recvonly),
            track("main_audio", TrackKind::Audio, TrackDirection::Recvonly),
        ]
    }

    fn resolve(names: &[&str]) -> Result<Vec<String>, OperatorError> {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        resolve_watch(&contract(), &names)
    }

    #[test]
    fn a_camera_name_watches_its_view() {
        assert_eq!(resolve(&["scene"]).unwrap(), ["scene_view"]);
    }

    #[test]
    fn any_other_name_watches_that_output_in_contract_order() {
        assert_eq!(
            resolve(&["main_audio", "scene_view", "main_video"]).unwrap(),
            ["main_video", "scene_view", "main_audio"]
        );
    }

    #[test]
    fn a_camera_and_its_view_named_together_watch_it_once() {
        assert_eq!(resolve(&["scene", "scene_view"]).unwrap(), ["scene_view"]);
    }

    #[test]
    fn nothing_named_watches_nothing() {
        assert!(resolve(&[]).unwrap().is_empty());
    }

    #[test]
    fn a_camera_without_a_view_an_input_or_an_unknown_name_is_refused() {
        for name in ["wrist", "mic", "elbow", "wrist_view"] {
            match resolve(&["scene", name]) {
                Err(OperatorError::UnknownTrack {
                    name: refused,
                    cameras,
                    outputs,
                }) => {
                    assert_eq!(refused, name);
                    assert_eq!(cameras, ["scene"]);
                    assert_eq!(outputs, ["main_video", "scene_view", "main_audio"]);
                }
                other => panic!("{name}: expected UnknownTrack, got {other:?}"),
            }
        }
    }

    #[test]
    fn an_operator_joins_without_resuming_anything() {
        let options = OperatorConfig::new("http://localhost:8080", "sess_1")
            .with_local(true)
            .reactor_options();
        assert!(!options.auto_resume_tracks);
        assert!(options.local);
        assert_eq!(options.api_url, "http://localhost:8080");
    }
}

//! What a [`Robot`](crate::Robot) connects to, and how.

use reactor_core::protocol::session::GenerationMode;
use reactor_core::reactor::ReactorOptions;

use crate::hold::DEFAULT_ACTION_TIMEOUT_MS;
use crate::join_role::ROBOT_ROLE;
use crate::reconnect::{ReconnectConfig, DEFAULT_RECONNECT};

/// How the model turns the robot's observations into actions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// The robot streams its cameras over media tracks and its state over the
    /// data channel; the model runs its policy at its own rate on the newest
    /// observation it has.
    #[default]
    Streamed,
    /// The model runs its policy once per step request, on the capture the
    /// request carries: each [`Robot::send`](crate::Robot::send) is one, with
    /// at most one step in flight and the newest capture waiting for it
    /// ([`stepped`](crate::stepped)).
    Stepped,
}

impl Mode {
    fn generation(self) -> GenerationMode {
        match self {
            Mode::Streamed => GenerationMode::Streamed,
            Mode::Stepped => GenerationMode::Stepped,
        }
    }
}

/// The configuration of a [`Robot`](crate::Robot).
///
/// Built with [`RobotConfig::new`], then adjusted with the `with_*` methods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RobotConfig {
    /// Base URL of the coordinator, or of a local runtime when `local` is set.
    pub api_url: String,
    /// The model to start a session of.
    pub model: String,
    /// How the model generates: [`Mode::Streamed`], the default, or
    /// [`Mode::Stepped`].
    pub mode: Mode,
    /// The cameras this robot publishes, by track name. Each must be a video
    /// input the model declares. Empty, the default, publishes every video
    /// input the model declares.
    pub cameras: Vec<String>,
    /// Talk to a local runtime's HTTP API instead of the coordinator.
    pub local: bool,
    /// Report each chunk [`Robot::execute`](crate::Robot::execute) played to
    /// the model with `executed`, as soon as every row of it was reached.
    /// On by default; off, the robot reports with
    /// [`Robot::executed`](crate::Robot::executed) itself, or not at all
    /// ([`executed`](crate::executed)).
    pub auto_executed: bool,
    /// How long the robot waits for its next chunk, in milliseconds, before
    /// it holds with `no_actions`: after the later of a chunk's arrival and
    /// the end of its last row, or, before the first chunk of a connection,
    /// after the first capture sent ([`hold`](crate::hold)). `None` never
    /// holds for that reason. [`DEFAULT_ACTION_TIMEOUT_MS`] by default.
    pub action_timeout_ms: Option<u64>,
    /// How the robot reconnects once its session stops being ready while it
    /// is connected ([`reconnect`](crate::reconnect)); `None` does not, and
    /// leaves the robot disconnected. [`DEFAULT_RECONNECT`] by default.
    pub reconnect: Option<ReconnectConfig>,
    /// The role the robot joins its session as, one of the model's roles.
    /// [`ROBOT_ROLE`] by default. Whatever its name, the model's `joined`
    /// must let the role step the policy, or the connect fails with
    /// [`JoinError::CannotStep`](crate::JoinError::CannotStep).
    pub role: String,
}

impl RobotConfig {
    /// A streamed robot of `model`, publishing every camera the model declares.
    pub fn new(api_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            api_url: api_url.into(),
            model: model.into(),
            mode: Mode::Streamed,
            cameras: Vec::new(),
            local: false,
            auto_executed: true,
            action_timeout_ms: Some(DEFAULT_ACTION_TIMEOUT_MS),
            reconnect: Some(DEFAULT_RECONNECT),
            role: ROBOT_ROLE.to_string(),
        }
    }

    /// Publishes only these cameras, by track name.
    pub fn with_cameras<I, S>(mut self, cameras: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.cameras = cameras.into_iter().map(Into::into).collect();
        self
    }

    /// Sets how the model generates.
    pub fn with_mode(mut self, mode: Mode) -> Self {
        self.mode = mode;
        self
    }

    /// Talks to a local runtime (`true`) or to the coordinator (`false`).
    pub fn with_local(mut self, local: bool) -> Self {
        self.local = local;
        self
    }

    /// Reports each chunk [`Robot::execute`](crate::Robot::execute) played
    /// (`true`, the default), or leaves the reports to the caller (`false`).
    pub fn with_auto_executed(mut self, auto_executed: bool) -> Self {
        self.auto_executed = auto_executed;
        self
    }

    /// Waits `action_timeout_ms` for the next chunk before holding with
    /// `no_actions`, or never holds for that reason with `None`.
    pub fn with_action_timeout_ms(mut self, action_timeout_ms: Option<u64>) -> Self {
        self.action_timeout_ms = action_timeout_ms;
        self
    }

    /// Reconnects as `reconnect` says once the session is lost, or never
    /// with `None`.
    pub fn with_reconnect(mut self, reconnect: Option<ReconnectConfig>) -> Self {
        self.reconnect = reconnect;
        self
    }

    /// Joins the session as `role` instead of [`ROBOT_ROLE`]: a role of the
    /// model's that steps the policy.
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = role.into();
        self
    }

    /// The options of the core client behind the robot.
    ///
    /// A robot sends its cameras and never watches the model's outputs, so it
    /// resumes none of them: `auto_resume_tracks` is off, and the runtime,
    /// which starts every output paused, sends the robot no media.
    pub(crate) fn reactor_options(&self) -> ReactorOptions {
        let mut options = ReactorOptions::new(&self.api_url, &self.model);
        options.auto_resume_tracks = false;
        options.generation = self.mode.generation();
        options.local = self.local;
        options
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_robot_resumes_no_output_and_streams() {
        let options = RobotConfig::new("http://localhost:8080", "robot-echo")
            .with_local(true)
            .reactor_options();
        assert!(!options.auto_resume_tracks);
        assert_eq!(options.generation, GenerationMode::Streamed);
        assert!(options.local);
        assert_eq!(options.api_url, "http://localhost:8080");
        assert_eq!(options.model_name, "robot-echo");
    }

    #[test]
    fn a_stepped_robot_asks_for_a_stepped_session() {
        let options = RobotConfig::new("http://localhost", "m")
            .with_mode(Mode::Stepped)
            .reactor_options();
        assert_eq!(options.generation, GenerationMode::Stepped);
        assert!(!options.auto_resume_tracks);
    }

    #[test]
    fn publishes_every_camera_unless_told_which() {
        let config = RobotConfig::new("http://localhost", "m");
        assert!(config.cameras.is_empty());
        assert_eq!(config.mode, Mode::Streamed);
        assert!(!config.local);
        assert!(config.auto_executed);
        assert!(!config.clone().with_auto_executed(false).auto_executed);
        assert_eq!(config.action_timeout_ms, Some(DEFAULT_ACTION_TIMEOUT_MS));
        assert_eq!(
            config
                .clone()
                .with_action_timeout_ms(None)
                .action_timeout_ms,
            None
        );
        assert_eq!(config.reconnect, Some(DEFAULT_RECONNECT));
        assert_eq!(config.clone().with_reconnect(None).reconnect, None);
        let config = config.with_cameras(["scene", "wrist"]);
        assert_eq!(config.cameras, ["scene", "wrist"]);
    }
}

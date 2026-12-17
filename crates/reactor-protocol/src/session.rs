//! Coordinator session lifecycle types (`POST /sessions`, `GET /sessions/{id}`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Server-side session state, as reported by `GET /sessions/{id}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SessionState {
    Created,
    Pending,
    Suspended,
    Waiting,
    Active,
    Inactive,
    Closed,
    /// Forward-compatibility: states added by newer servers.
    #[serde(other)]
    Unknown,
}

impl SessionState {
    /// Terminal states: the session can never become usable again.
    pub fn is_terminal(&self) -> bool {
        matches!(self, SessionState::Inactive | SessionState::Closed)
    }
}

/// Identifies the SDK making a request (sent in session creation and all
/// signaling requests).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub sdk_version: String,
    pub sdk_type: String,
}

/// A transport protocol the client supports / the server selected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportDeclaration {
    pub protocol: String,
    pub version: String,
}

impl TransportDeclaration {
    pub fn webrtc() -> Self {
        Self {
            protocol: "webrtc".to_string(),
            version: crate::REACTOR_WEBRTC_VERSION.to_string(),
        }
    }
}

/// Model selection in a session-creation request and echo in responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelConfig {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Media kind of a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackKind {
    Audio,
    Video,
}

/// Direction of a track from the client's perspective.
/// `Recvonly` tracks are model output; `Sendonly` tracks are client input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackDirection {
    Recvonly,
    Sendonly,
}

impl TrackDirection {
    pub fn as_str(&self) -> &'static str {
        match self {
            TrackDirection::Recvonly => "recvonly",
            TrackDirection::Sendonly => "sendonly",
        }
    }
}

/// A track the runtime exposes, advertised in [`Capabilities`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackCapability {
    pub name: String,
    pub kind: TrackKind,
    pub direction: TrackDirection,
    /// Whether the track takes streams: runs of frames with a start and an
    /// end, sent on the data channel. A runtime that supports them marks
    /// every input track; an older runtime leaves the key out, which reads
    /// as `false`. Experimental: may change in a minor release.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub streams: bool,
}

/// A command the model accepts, advertised in [`Capabilities`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandCapability {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
}

/// Runtime capabilities, populated on the session once the runtime accepted it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    pub protocol_version: String,
    /// Empty when the model declares no tracks, which the coordinator sends
    /// by leaving the key out.
    #[serde(default)]
    pub tracks: Vec<TrackCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<CommandCapability>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emission_fps: Option<f64>,
}

/// Server version info echoed on session creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub server_version: String,
}

/// How a session generates its output.
///
/// Requested on session creation — the platform's `extra_configs.generation`,
/// or the top-level `generation` key of a local runtime's `/start_session`
/// body — and echoed back as the session descriptor's top-level
/// [`GENERATION_KEY`] by a runtime that started in that mode. A runtime that
/// predates stepped generation ignores the key and echoes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GenerationMode {
    /// Continuous generation over media tracks. What every session did before
    /// the mode existed, and what a session without the key still does.
    #[default]
    Streamed,
    /// One step per request: the client sends a `RequestStep` on the data
    /// channel and gets that step's output back as one `StepResult`.
    Stepped,
}

impl GenerationMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            GenerationMode::Streamed => "streamed",
            GenerationMode::Stepped => "stepped",
        }
    }
}

impl std::fmt::Display for GenerationMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Key naming the [`GenerationMode`] in a session-creation request and in the
/// session descriptor that echoes it.
pub const GENERATION_KEY: &str = "generation";

/// `POST /sessions` request body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    pub model: ModelConfig,
    pub client_info: ClientInfo,
    pub supported_transports: Vec<TransportDeclaration>,
    /// Free-form model arguments (JS SDK wire name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_args: Option<Value>,
    /// Free-form model arguments (Python SDK wire name, kept for compatibility).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_configs: Option<Value>,
}

/// Why and when a session ended: the `ended` object of `GET /sessions/{id}`.
///
/// Only the platform writes it, so `message` can carry a caller's own words:
/// read `reason` first, because it names who wrote `message`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionEnd {
    /// When the platform recorded the end (RFC 3339). This is later than the
    /// moment the model stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// The end reason by name, for example `START_REFUSED`. `None` when
    /// nothing recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What the author that `reason` names said, for example the runtime's
    /// account of a start it refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Session resource returned by `POST /sessions` (slim) and
/// `GET /sessions/{id}` (progressively populated while the runtime spins up).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionResponse {
    pub session_id: String,
    pub state: SessionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_info: Option<ServerInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_transport: Option<TransportDeclaration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
    /// Why the session ended. Only a closed session has it, and only from a
    /// Coordinator that records it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<SessionEnd>,
    /// Unknown / newer fields are preserved rather than rejected.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl SessionResponse {
    /// A session is connectable once the runtime accepted it: a transport was
    /// selected and capabilities are published.
    pub fn is_ready(&self) -> bool {
        self.capabilities.is_some() && self.selected_transport.is_some()
    }

    /// The generation mode the runtime reports it started in, as sent: the
    /// descriptor's top-level [`GENERATION_KEY`]. `None` from a runtime that
    /// does not echo one — which is every runtime without stepped generation.
    pub fn generation(&self) -> Option<&str> {
        self.extra.get(GENERATION_KEY).and_then(Value::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_response_round_trip() {
        let json = r#"{
            "session_id": "sess_abc",
            "state": "ACTIVE",
            "cluster": "us-west",
            "selected_transport": {"protocol": "webrtc", "version": "1.0"},
            "capabilities": {
                "protocol_version": "1.0",
                "tracks": [
                    {"name": "main_video", "kind": "video", "direction": "recvonly"},
                    {"name": "input_audio", "kind": "audio", "direction": "sendonly"}
                ],
                "commands": [{"name": "set_prompt", "description": "Set the prompt"}],
                "emission_fps": 30.0
            },
            "some_future_field": {"x": 1}
        }"#;
        let resp: SessionResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.state, SessionState::Active);
        assert!(resp.is_ready());
        let caps = resp.capabilities.as_ref().unwrap();
        assert_eq!(caps.tracks[0].direction, TrackDirection::Recvonly);
        assert_eq!(caps.tracks[1].kind, TrackKind::Audio);
        assert!(resp.extra.contains_key("some_future_field"));

        let back = serde_json::to_value(&resp).unwrap();
        assert_eq!(back["some_future_field"]["x"], 1);
    }

    /// A model with no tracks is described without the `tracks` key at all.
    #[test]
    fn capabilities_without_tracks_have_none() {
        let caps: Capabilities = serde_json::from_str(r#"{"protocol_version": "1.0"}"#).unwrap();
        assert!(caps.tracks.is_empty());

        let resp: SessionResponse = serde_json::from_str(
            r#"{
                "session_id": "sess_abc",
                "state": "ACTIVE",
                "capabilities": {"protocol_version": "1.0", "commands": []}
            }"#,
        )
        .unwrap();
        assert_eq!(resp.capabilities.unwrap().tracks, []);
    }

    /// A runtime that supports streams marks its input tracks; an older one
    /// leaves the key out, and the track reads as taking none.
    #[test]
    fn a_track_says_whether_it_takes_streams() {
        let caps: Capabilities = serde_json::from_str(
            r#"{
                "protocol_version": "1.0",
                "tracks": [
                    {"name": "mic", "kind": "audio", "direction": "sendonly", "streams": true},
                    {"name": "main_video", "kind": "video", "direction": "recvonly"}
                ]
            }"#,
        )
        .unwrap();
        assert!(caps.tracks[0].streams);
        assert!(!caps.tracks[1].streams);

        let back = serde_json::to_value(&caps.tracks).unwrap();
        assert_eq!(back[0]["streams"], true);
        assert!(back[1].get("streams").is_none());
    }

    #[test]
    fn a_closed_session_carries_why_it_ended() {
        let json = r#"{
            "session_id": "sess_abc",
            "state": "CLOSED",
            "ended": {
                "at": "2026-10-29T14:54:44.384471865Z",
                "reason": "START_REFUSED",
                "message": "generation 'stepped' needs a model that runs the default step loop"
            }
        }"#;
        let resp: SessionResponse = serde_json::from_str(json).unwrap();
        let ended = resp.ended.as_ref().unwrap();
        assert_eq!(ended.reason.as_deref(), Some("START_REFUSED"));
        assert_eq!(
            ended.message.as_deref(),
            Some("generation 'stepped' needs a model that runs the default step loop")
        );
        assert!(!resp.extra.contains_key("ended"));

        let open: SessionResponse =
            serde_json::from_str(r#"{"session_id": "sess_abc", "state": "ACTIVE"}"#).unwrap();
        assert!(open.ended.is_none());
    }

    #[test]
    fn terminal_states() {
        assert!(SessionState::Closed.is_terminal());
        assert!(SessionState::Inactive.is_terminal());
        assert!(!SessionState::Active.is_terminal());
        let s: SessionState = serde_json::from_str("\"SOME_NEW_STATE\"").unwrap();
        assert_eq!(s, SessionState::Unknown);
    }

    #[test]
    fn create_session_request_shape() {
        let req = CreateSessionRequest {
            model: ModelConfig {
                name: "my-model".into(),
                version: None,
            },
            client_info: ClientInfo {
                sdk_version: "0.1.0".into(),
                sdk_type: "rust".into(),
            },
            supported_transports: vec![TransportDeclaration::webrtc()],
            extra_args: None,
            extra_configs: None,
        };
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["model"]["name"], "my-model");
        assert_eq!(v["supported_transports"][0]["protocol"], "webrtc");
        assert!(v.get("extra_args").is_none());
    }

    #[test]
    fn generation_mode_wire_names() {
        assert_eq!(
            serde_json::to_value(GenerationMode::Stepped).unwrap(),
            "stepped"
        );
        assert_eq!(
            serde_json::to_value(GenerationMode::Streamed).unwrap(),
            "streamed"
        );
        assert_eq!(GenerationMode::default(), GenerationMode::Streamed);
    }

    #[test]
    fn the_echoed_generation_is_read_from_the_descriptor() {
        let echoed: SessionResponse = serde_json::from_str(
            r#"{"session_id": "s", "state": "ACTIVE", "generation": "stepped"}"#,
        )
        .unwrap();
        assert_eq!(echoed.generation(), Some("stepped"));

        let silent: SessionResponse =
            serde_json::from_str(r#"{"session_id": "s", "state": "ACTIVE"}"#).unwrap();
        assert_eq!(silent.generation(), None);
    }
}

//! The `#[wasm_bindgen]` client: everything JavaScript touches.
//!
//! Naming follows the JS SDK, not Rust: `#[wasm_bindgen(js_name = ...)]`
//! everywhere the two disagree, so the TypeScript layer reads like TypeScript.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures::channel::{mpsc, oneshot};
use futures::future::{FutureExt, Shared};
use futures::StreamExt;
use js_sys::Function;
use serde::Deserialize;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{spawn_local, JsFuture};

use reactor_core::backoff::PollConfig;
use reactor_core::error::{CoreError, ErrorDetails, ReactorError};
use reactor_core::events::ReactorEvent;
use reactor_core::input_stream::InputStream;
use reactor_core::peer::{PeerEvent, PeerTransport};
use reactor_core::protocol::session::{
    GenerationMode, TrackCapability, TrackDirection as SessionTrackDirection,
    TrackKind as SessionTrackKind,
};
use reactor_core::protocol::upload::FileRef;
use reactor_core::protocol::wire::v1::platform::{
    ClientConnectionStat, ClientTrackStat, FrameStage, TrackDirection, TrackKind,
};
use reactor_core::reactor::{ConnectOptions, Reactor, ReactorDeps, ReactorOptions};
use reactor_core::stats::{bounded_name, client_track_codec};
use reactor_core::step::{LocalStepCodecs, PixelLayout, StepCodec, StepCommand};

use crate::auth::WasmAuthProvider;
use crate::http::WasmHttpClient;
use crate::limits;
use crate::peer::WasmPeerTransport;
use crate::pixels::{check_encoded, check_size, EncodedCodec, PixelFormat};
use crate::platform::WasmPlatform;
use crate::step::{output_to_js, StepCommandJson};
use crate::types::{
    CapabilitiesListener, CapabilitiesOutput, ClientConnectionStatInput, ClientOptionsInput,
    ClientTrackStatsInput, ClipOutput, CommandData, CommandReply, ConnectOptionsInput,
    EncodedVideoCodecInput, EncodedVideoCodecsInput, ErrorListener, FileRefOutput, JwtSourceInput,
    MessageListener, PixelFormatInput, ReactorErrorOutput, SchemaOutput, SessionIdListener,
    SessionInfoOutput, Status, StatusListener, StepCommandsInput, StepFrameEncodingsOutput,
    StepStateInput, StringsOutput, TrackListener, TrackMappingOutput, TracksOutput, UploadsInput,
};

/// Coordinator URL used when none is given.
const DEFAULT_API_URL: &str = "https://api.reactor.inc";
/// Coordinator URL used when none is given and `local` is set — the address
/// `reactor-runtime` serves its local HTTP API on, matching the JS SDK.
const DEFAULT_LOCAL_API_URL: &str = "http://localhost:8080";
/// SDK type reported to the coordinator in `client_info`.
const SDK_TYPE: &str = "js";

// ── Options ───────────────────────────────────────────────────────────────────

/// Construction options, as a plain JS object.
///
/// Only `modelName` is required. Every duration is milliseconds, matching JS
/// conventions rather than the core's `Duration`s.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ClientOptions {
    api_url: Option<String>,
    model_name: String,
    local: bool,
    sdk_type: Option<String>,
    sdk_version: Option<String>,
    /// Resume every recvonly track once connected. Default `true`; overridable
    /// per connect.
    auto_resume_tracks: Option<bool>,
    /// Free-form model arguments sent on session creation.
    extra_args: Option<serde_json::Value>,
    heartbeat_interval_ms: Option<u64>,
    ready_timeout_ms: Option<u64>,
    control_request_timeout_ms: Option<u64>,
    clip_request_timeout_ms: Option<u64>,
    max_session_attempts: Option<u32>,
    max_sdp_attempts: Option<u32>,
    /// Initial delay before the first SDP-answer poll retry.
    sdp_backoff_initial_ms: Option<u64>,
    /// Cap on the exponential backoff between SDP-answer poll retries.
    sdp_backoff_max_ms: Option<u64>,
    /// Growth factor applied to the delay between SDP-answer poll retries.
    sdp_backoff_multiplier: Option<f64>,
    /// See `ReactorOptions::preset_tracks`.
    model_tracks: Option<Vec<TrackCapability>>,
    /// `"streamed"` (the default) or `"stepped"`. See `ReactorOptions::generation`.
    generation: Option<GenerationMode>,
    /// How long `step()` waits for a step's result, generation included.
    step_timeout_ms: Option<u64>,
    /// The largest data-channel message, in bytes, the client declares and
    /// accepts; see [`limits::DEFAULT_MAX_MESSAGE_SIZE`].
    max_message_size: Option<u64>,
    /// `"off"`, `"error"`, `"warn"`, `"info"`, `"debug"` or `"trace"`.
    /// Defaults to `"warn"`: the core logs freely at debug, and a browser
    /// console is a user-facing surface.
    log_level: Option<String>,
}

impl ClientOptions {
    fn into_reactor_options(self) -> Result<ReactorOptions, JsValue> {
        if self.model_name.is_empty() {
            return Err(invalid("options.modelName is required"));
        }
        let api_url = self.api_url.unwrap_or_else(|| {
            if self.local {
                DEFAULT_LOCAL_API_URL.to_string()
            } else {
                DEFAULT_API_URL.to_string()
            }
        });

        let mut options = ReactorOptions::new(api_url, self.model_name);
        options.local = self.local;
        options.sdk_type = self.sdk_type.unwrap_or_else(|| SDK_TYPE.to_string());
        if let Some(version) = self.sdk_version {
            options.sdk_version = version;
        }
        if let Some(auto_resume) = self.auto_resume_tracks {
            options.auto_resume_tracks = auto_resume;
        }
        options.extra_args = self.extra_args;
        if let Some(ms) = self.heartbeat_interval_ms {
            options.heartbeat_interval = Duration::from_millis(ms);
        }
        if let Some(ms) = self.ready_timeout_ms {
            options.ready_timeout = Duration::from_millis(ms);
        }
        if let Some(ms) = self.control_request_timeout_ms {
            options.control_request_timeout = Duration::from_millis(ms);
        }
        if let Some(ms) = self.clip_request_timeout_ms {
            options.clip_request_timeout = Duration::from_millis(ms);
        }
        if let Some(attempts) = self.max_session_attempts {
            options.session_poll = PollConfig {
                max_attempts: attempts,
                ..options.session_poll
            };
        }
        if let Some(attempts) = self.max_sdp_attempts {
            options.sdp_poll = PollConfig {
                max_attempts: attempts,
                ..options.sdp_poll
            };
        }
        if let Some(ms) = self.sdp_backoff_initial_ms {
            options.sdp_poll = PollConfig {
                initial: Duration::from_millis(ms),
                ..options.sdp_poll
            };
        }
        if let Some(ms) = self.sdp_backoff_max_ms {
            options.sdp_poll = PollConfig {
                max: Duration::from_millis(ms),
                ..options.sdp_poll
            };
        }
        if let Some(multiplier) = self.sdp_backoff_multiplier {
            options.sdp_poll = PollConfig {
                multiplier,
                ..options.sdp_poll
            };
        }
        options.preset_tracks = self.model_tracks;
        if let Some(generation) = self.generation {
            options.generation = generation;
        }
        if let Some(ms) = self.step_timeout_ms {
            options.step_timeout = Duration::from_millis(ms);
        }
        // The browser decodes encoded step frames itself, on WebCodecs: the
        // core hands them up as they arrived.
        options.pass_encoded_step_frames = true;
        Ok(options)
    }
}

/// Per-connect options, as a plain JS object. All fields optional.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct JsConnectOptions {
    /// Adopt a session someone else created (a backend, another client).
    session_id: Option<String>,
    /// Use a connection id already registered under that session.
    connection_id: Option<u32>,
    auto_resume_tracks: Option<bool>,
    /// SDP-answer poll attempts before giving up.
    max_attempts: Option<u32>,
}

impl From<JsConnectOptions> for ConnectOptions {
    fn from(options: JsConnectOptions) -> Self {
        let mut connect = ConnectOptions::default();
        connect.session_id = options.session_id;
        connect.connection_id = options.connection_id;
        connect.auto_resume_tracks = options.auto_resume_tracks;
        connect.max_sdp_attempts = options.max_attempts;
        connect
    }
}

// ── Callbacks ─────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Callbacks {
    status_changed: Option<Function>,
    session_id_changed: Option<Function>,
    message: Option<Function>,
    runtime_message: Option<Function>,
    track_received: Option<Function>,
    error: Option<Function>,
    capabilities_received: Option<Function>,
}

type SharedCallbacks = Rc<RefCell<Callbacks>>;

/// Resolves when the client is dropped. Cloneable, so every task the client
/// spawns can wait on the same signal.
type Shutdown = Shared<oneshot::Receiver<()>>;

/// Run `task` until it finishes or the client is dropped, whichever comes first.
///
/// Every one of these tasks holds the reactor, and the reactor holds the
/// transport whose sender feeds the pump — a cycle that dropping the JS handle
/// cannot break on its own. Cancelling them on shutdown is what lets the whole
/// graph go.
fn spawn_until_shutdown(shutdown: Shutdown, task: impl std::future::Future<Output = ()> + 'static) {
    spawn_local(async move {
        futures::future::select(Box::pin(task), shutdown).await;
    });
}

/// Call a listener, if one is registered.
///
/// A listener that throws is logged and swallowed: it is application code
/// running on our event loop, and letting it abort the loop would take the
/// session down with it.
fn call(callback: &Option<Function>, arguments: &[JsValue]) {
    let Some(callback) = callback else { return };
    let array = js_sys::Array::new();
    for argument in arguments {
        array.push(argument);
    }
    if let Err(error) = js_sys::Reflect::apply(callback, &JsValue::null(), &array) {
        log::error!(
            "[reactor-wasm] event listener threw: {}",
            crate::http::describe(&error)
        );
    }
}

// ── Client ────────────────────────────────────────────────────────────────────

/// The Reactor client, as JavaScript sees it.
///
/// ```js
/// import init, { ReactorClient } from "@reactor-team/reactor-wasm";
///
/// await init();
/// const client = new ReactorClient({ modelName: "my-model" }, () => getToken());
/// client.onStatusChanged((status) => console.log(status));
/// client.onTrackReceived((name, mid) => {
///   video.srcObject = client.getStreamByMid(mid);
/// });
/// await client.connect();
/// await client.sendCommand("set_prompt", { prompt: "a cat" });
/// ```
#[wasm_bindgen]
pub struct ReactorClient {
    // `Arc` rather than `Rc` because the core's `Reactor::open_stream` hands
    // a stream a weak reference to its client, which is a `sync::Weak`.
    reactor: Arc<Reactor>,
    // `Arc` rather than `Rc` because the core's dependency aliases are `Arc<dyn
    // …>` on every target; the client keeps the concrete type alongside so it
    // can reach the browser objects the traits have no vocabulary for.
    peer: Arc<WasmPeerTransport>,
    auth: Arc<WasmAuthProvider>,
    callbacks: SharedCallbacks,
    /// Whether the session generates one `step()` at a time. Input tracks
    /// then have no RTP sender: their frames are pushed and ride the step.
    stepped: bool,
    /// Dropped by `Drop`, which is what ends the spawned tasks.
    shutdown_tx: Option<oneshot::Sender<()>>,
    shutdown: Shutdown,
}

#[wasm_bindgen]
impl ReactorClient {
    /// Create a client.
    ///
    /// * `options` — see the `ClientOptions` fields; `modelName` is required.
    /// * `jwt` — a token string, a `(context) => string | Promise<string>`
    ///   resolver called before every authenticated request with the session
    ///   it is for, or `null` for an unauthenticated local runtime.
    ///   Replaceable later with `setJwt`.
    #[wasm_bindgen(constructor)]
    // The dependencies below are `Arc`s without being `Send` or `Sync` — see the
    // note on the struct's fields.
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn new(
        options: ClientOptionsInput,
        jwt: Option<JwtSourceInput>,
    ) -> Result<ReactorClient, JsValue> {
        let options: ClientOptions = serde_wasm_bindgen::from_value(options.into())
            .map_err(|e| invalid(&format!("options: {e}")))?;
        init_logging(options.log_level.as_deref());
        let max_message_size =
            limits::max_message_size(options.max_message_size).map_err(|e| invalid(&e))?;
        let options = options.into_reactor_options()?;
        let stepped = options.generation == GenerationMode::Stepped;

        let auth = Arc::new(WasmAuthProvider::new());
        auth.set(jwt.map(JsValue::from).unwrap_or(JsValue::UNDEFINED))
            .map_err(|e| error_value(&e.details(None)))?;

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let shutdown = shutdown_rx.shared();

        let (peer_event_tx, peer_event_rx) = mpsc::unbounded::<PeerEvent>();
        let peer = Arc::new(WasmPeerTransport::new(peer_event_tx, max_message_size));
        let callbacks: SharedCallbacks = Rc::new(RefCell::new(Callbacks::default()));

        // Under wasm the core's `Shared*` aliases drop their `Send + Sync`
        // bound, which is what lets a transport built out of browser handles be
        // one of them at all.
        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: Arc::new(WasmHttpClient),
                auth: auth.clone() as reactor_core::SharedAuth,
                platform: Arc::new(WasmPlatform),
                peer: peer.clone() as reactor_core::SharedPeer,
            },
            options,
        ));

        // Pump: WebRTC callbacks → core.
        {
            let reactor = reactor.clone();
            let mut peer_events = peer_event_rx;
            spawn_until_shutdown(shutdown.clone(), async move {
                while let Some(event) = peer_events.next().await {
                    reactor.handle_peer_event(event).await;
                }
            });
        }

        // ICE flush: candidate POSTs off the pump, once per handle (REA-7305).
        {
            let reactor = reactor.clone();
            spawn_until_shutdown(
                shutdown.clone(),
                async move { reactor.run_ice_flush().await },
            );
        }

        // Dispatch: core events → JS listeners.
        {
            let mut events = reactor.subscribe();
            let callbacks = callbacks.clone();
            spawn_until_shutdown(shutdown.clone(), async move {
                while let Some(event) = events.next().await {
                    dispatch(&callbacks, event);
                }
            });
        }

        Ok(ReactorClient {
            reactor,
            peer,
            auth,
            callbacks,
            stepped,
            shutdown_tx: Some(shutdown_tx),
            shutdown,
        })
    }

    // ── Configuration ─────────────────────────────────────────────────────────

    /// Replace the token source. Takes effect on the next request, so this is
    /// how a client built before sign-in gets its token.
    #[wasm_bindgen(js_name = setJwt)]
    pub fn set_jwt(&self, jwt: Option<JwtSourceInput>) -> Result<(), JsValue> {
        self.auth
            .set(jwt.map(JsValue::from).unwrap_or(JsValue::UNDEFINED))
            .map_err(|e| error_value(&e.details(Some("setJwt"))))
    }

    // ── Lifecycle ─────────────────────────────────────────────────────────────

    /// Create (or adopt) a session and bring up the transport.
    pub async fn connect(&self, options: Option<ConnectOptionsInput>) -> Result<(), JsValue> {
        let options: JsConnectOptions = from_optional(options, "connect options")?;
        self.reactor
            .connect(options.into())
            .await
            .map_err(|e| error_value(&e.details(Some("connect"))))?;
        self.start_heartbeat();
        Ok(())
    }

    /// Tear down the transport and end the session server-side — unless this
    /// client only adopted the session, in which case it stays alive for
    /// whoever created it.
    pub async fn disconnect(&self) -> Result<(), JsValue> {
        self.reactor
            .disconnect(false)
            .await
            .map_err(|e| error_value(&e.details(Some("disconnect"))))
    }

    /// Rebuild the transport on the same session, without ending it.
    ///
    /// Only `maxAttempts` applies here — the rest of `ConnectOptions` (session
    /// adoption, connection id, auto-resume) only makes sense at initial
    /// connect time, same as the JS SDK's own `reconnect()` always ignored
    /// them.
    pub async fn reconnect(&self, options: Option<ConnectOptionsInput>) -> Result<(), JsValue> {
        let options: JsConnectOptions = from_optional(options, "reconnect options")?;
        self.reactor
            .reconnect(options.max_attempts)
            .await
            .map_err(|e| error_value(&e.details(Some("reconnect"))))?;
        self.start_heartbeat();
        Ok(())
    }

    // ── Messaging ─────────────────────────────────────────────────────────────

    /// Send a command to the model and resolve with its reply.
    ///
    /// * `data` — a JSON-serializable object.
    /// * `uploads` — optional `{ param: FileRef }` map, from `uploadFile`.
    ///
    /// Resolves with `{ type, data }`, or `undefined` when the model's handler
    /// acknowledged the command without answering.
    #[wasm_bindgen(js_name = sendCommand)]
    pub async fn send_command(
        &self,
        command: String,
        data: Option<CommandData>,
        uploads: Option<UploadsInput>,
    ) -> Result<CommandReply, JsValue> {
        let data: serde_json::Value = match data.map(JsValue::from).filter(|d| !d.is_null()) {
            Some(data) => serde_wasm_bindgen::from_value(data)
                .map_err(|e| invalid(&format!("command data: {e}")))?,
            None => serde_json::json!({}),
        };
        let uploads: Option<BTreeMap<String, FileRef>> = from_optional(uploads, "command uploads")?;

        let reply = self
            .reactor
            .send_command(&command, data, uploads)
            .await
            .map_err(|e| error_value(&e.details(Some("sendCommand"))))?;
        cast(&reply)
    }

    /// Request the model's command schema (an OpenAPI document).
    #[wasm_bindgen(js_name = requestSchema)]
    pub async fn request_schema(&self) -> Result<SchemaOutput, JsValue> {
        let schema = self
            .reactor
            .request_schema()
            .await
            .map_err(|e| error_value(&e.details(Some("requestSchema"))))?;
        cast(&schema)
    }

    // ── Tracks ────────────────────────────────────────────────────────────────

    /// Claim a sendonly track and start sending `track` on it.
    ///
    /// In a stepped session the track has no RTP sender, so there is nothing
    /// to attach a `MediaStreamTrack` to: `publishTrack(name)` only claims the
    /// track, and its frames come from `pushVideoFrame` / `pushAudioFrame`.
    /// A `MediaStreamTrack` passed there is ignored, with a warning.
    #[wasm_bindgen(js_name = publishTrack)]
    pub async fn publish_track(
        &self,
        name: String,
        track: Option<web_sys::MediaStreamTrack>,
    ) -> Result<(), JsValue> {
        let track = match (self.stepped, track) {
            (true, Some(_)) => {
                log::warn!(
                    "publishTrack('{name}'): ignoring the MediaStreamTrack; a stepped session \
                     sends no RTP and takes frames through pushVideoFrame / pushAudioFrame"
                );
                None
            }
            (true, None) => None,
            (false, Some(track)) => Some(track),
            (false, None) => {
                return Err(invalid(&format!(
                    "publishTrack('{name}') needs a MediaStreamTrack in a streamed session"
                )))
            }
        };
        // Claim the slot first (a control round-trip): attaching media to a
        // track the runtime has not accepted would send into a void.
        self.reactor
            .publish_track(&name)
            .await
            .map_err(|e| error_value(&e.details(Some("publishTrack"))))?;
        let Some(track) = track else {
            return Ok(());
        };
        self.peer
            .replace_sender_track(&name, Some(&track))
            .await
            .map_err(|e| error_value(&e.details(Some("publishTrack"))))
    }

    /// Stop sending on a published track and release it.
    #[wasm_bindgen(js_name = unpublishTrack)]
    pub async fn unpublish_track(&self, name: String) -> Result<(), JsValue> {
        self.reactor
            .unpublish_track(&name)
            .map_err(|e| error_value(&e.details(Some("unpublishTrack"))))?;
        if self.stepped {
            // No sender to detach: a stepped input track never had one.
            return Ok(());
        }
        self.peer
            .replace_sender_track(&name, None)
            .await
            .map_err(|e| error_value(&e.details(Some("unpublishTrack"))))
    }

    /// Stop receiving a track: the receiver goes inactive and the runtime stops
    /// producing it.
    #[wasm_bindgen(js_name = pauseTrack)]
    pub async fn pause_track(&self, name: String) -> Result<(), JsValue> {
        self.reactor
            .pause_track(&name)
            .await
            .map_err(|e| error_value(&e.details(Some("pauseTrack"))))
    }

    /// Resume a paused track.
    #[wasm_bindgen(js_name = resumeTrack)]
    pub async fn resume_track(&self, name: String) -> Result<(), JsValue> {
        self.reactor
            .resume_track(&name)
            .await
            .map_err(|e| error_value(&e.details(Some("resumeTrack"))))
    }

    /// Restart output track `name`'s encoded step frames: the runtime starts
    /// its next frames at a keyframe. For the SDK, when the decoder it feeds
    /// for the track lost its stream. The track stays paused or resumed as
    /// the caller left it.
    #[wasm_bindgen(js_name = restartTrackStream)]
    pub fn restart_track_stream(&self, name: String) -> Result<(), JsValue> {
        self.reactor
            .restart_track_stream(&name)
            .map_err(|e| error_value(&e.details(Some("restartTrackStream"))))
    }

    /// Bound what one sender may spend, in bits per second. `undefined` or a
    /// negative value leaves a bound at the browser default.
    ///
    /// This is the ceiling that actually caps a video encoder. With nothing set,
    /// a Chromium-based browser derives a maximum from the frame size alone, and
    /// that maximum is 2500 kbps for anything above 960x540 — so 720p and 1080p
    /// senders cap at 2.5 Mbps until this raises them.
    ///
    /// `minBps` is non-standard: Chromium honours it, other engines ignore it.
    ///
    /// There is deliberately no connection-wide counterpart. The browser exposes
    /// no equivalent of libwebrtc's `PeerConnection::SetBitrate`, and a method
    /// that quietly did nothing would be worse than its absence.
    #[wasm_bindgen(js_name = setTrackBitrate)]
    pub async fn set_track_bitrate(
        &self,
        name: String,
        min_bps: Option<i32>,
        max_bps: Option<i32>,
    ) -> Result<(), JsValue> {
        let bound = |v: Option<i32>| v.filter(|n| *n >= 0);
        self.reactor
            .set_track_bitrate(&name, bound(min_bps), bound(max_bps))
            .await
            .map_err(|e| error_value(&e.details(Some("setTrackBitrate"))))
    }

    /// The tracks the runtime declared for this session:
    /// `[{ name, kind, direction }]`. Empty until capabilities arrive.
    pub fn tracks(&self) -> Result<TracksOutput, JsValue> {
        cast(&self.reactor.tracks())
    }

    /// The negotiated `name` → `mid` mapping: `[{ name, kind, direction, mid }]`.
    #[wasm_bindgen(js_name = trackMapping)]
    pub fn track_mapping(&self) -> Result<TrackMappingOutput, JsValue> {
        cast(&self.reactor.track_mapping())
    }

    /// Names of the tracks currently paused.
    #[wasm_bindgen(js_name = pausedTracks)]
    pub fn paused_tracks(&self) -> Result<StringsOutput, JsValue> {
        cast(&self.reactor.paused_tracks())
    }

    // ── Stepped generation ────────────────────────────────────────────────────

    /// Run one step of a stepped session and resolve with what it produced.
    ///
    /// * `state` — an object of the model's state fields, each applied as its
    ///   `set_<key>` command before `commands`; `null`/`undefined` for none.
    /// * `commands` — `[{ command, data? }]`, run in order after the state.
    ///
    /// Every frame still buffered rides this one, and belongs to it: when the
    /// request cannot be sent the step fails and its frames are dropped, not
    /// kept for the next step. Rejects with the core's code:
    /// `step_refused` (a request that fails the runtime's check changes
    /// nothing; one the model's `process_input()` turns down keeps its state
    /// keys and commands applied and its frames buffered on the input tracks
    /// for the next step; `entry` names the part at fault),
    /// `step_not_ready` (the session cannot take a step yet; the step did not
    /// run), `step_command_failed` (a state key or command failed; the calls
    /// before it stay applied and the step did not run; `entry` names the call
    /// and `command_code` its handler's code), `step_session_ended`
    /// (the session ended before the result came back),
    /// `step_result_too_large`, `MESSAGE_TOO_LARGE` (the request is over the
    /// data channel's message limit; nothing was sent),
    /// `UNSUPPORTED_FRAME_ENCODING`, or the code of whatever else failed the
    /// step (`DISCONNECTED`, `REQUEST_TIMEOUT`, …).
    ///
    /// The step is checked and its frames taken before this returns, so a
    /// frame pushed once it has returned goes to the next step. A step refused
    /// by those checks throws rather than rejecting.
    ///
    /// An encoded output frame comes up still encoded (`keyframe` marks one),
    /// for the SDK to decode; `restartTrackStream()` restarts a track whose
    /// decoder lost its stream.
    #[wasm_bindgen(unchecked_return_type = "Promise<StepResult>")]
    pub fn step(
        &self,
        state: Option<StepStateInput>,
        commands: Option<StepCommandsInput>,
    ) -> Result<js_sys::Promise, JsValue> {
        let (state, commands) = step_input(state, commands)?;
        // Synchronous, unlike the send: an async export first runs in a later
        // microtask, which would leave the buffer open to pushes made after
        // this call returned.
        let request = self
            .reactor
            .begin_step(state, commands)
            .map_err(|e| error_value(&e.details(Some("step"))))?;
        let reactor = Arc::clone(&self.reactor);
        Ok(wasm_bindgen_futures::future_to_promise(async move {
            let output = reactor
                .send_step(request)
                .await
                .map_err(|e| error_value(&e.details(Some("step"))))?;
            output_to_js(output)
        }))
    }

    /// Whether `step(state, commands)` would be refused now, for the session or
    /// for its state and commands: throws what `step()` would throw, and takes
    /// no frames. `step()`'s own checks, run before a step's media is pushed,
    /// so a refused step leaves the buffer as the caller left it.
    #[wasm_bindgen(js_name = checkStep)]
    pub fn check_step(
        &self,
        state: Option<StepStateInput>,
        commands: Option<StepCommandsInput>,
    ) -> Result<(), JsValue> {
        let (state, commands) = step_input(state, commands)?;
        self.reactor
            .check_step(&state, &commands)
            .map_err(|e| error_value(&e.details(Some("step"))))
    }

    /// Push a video frame on the sendonly track `name`: sent to the runtime at
    /// once in a ready session whose runtime takes pushed frames, buffered for
    /// the next `step()` otherwise.
    ///
    /// * `data` — `width * height` pixels in `format`: `"rgba"` (the default,
    ///   what `ImageData` holds), `"rgb"` or `"bgra"`. Sent as RGB.
    /// * `metadata` — opaque bytes the frame carries to the model.
    /// * `captureTimeUs` — when the frame was captured, in microseconds.
    ///
    /// Stepped sessions only: a streamed session sends media from a
    /// `MediaStreamTrack` given to `publishTrack`.
    #[wasm_bindgen(js_name = pushVideoFrame)]
    #[allow(clippy::too_many_arguments)]
    pub fn push_video_frame(
        &self,
        name: String,
        data: &[u8],
        width: u32,
        height: u32,
        format: Option<PixelFormatInput>,
        metadata: Option<Vec<u8>>,
        capture_time_us: Option<f64>,
    ) -> Result<(), JsValue> {
        let format = self.video_frame_format(&name, data.len(), width, height, format)?;
        let layout = match format {
            PixelFormat::Rgba => PixelLayout::Rgba,
            PixelFormat::Rgb => PixelLayout::Rgb,
            PixelFormat::Bgra => PixelLayout::Bgra,
        };
        let capture_time_us = capture_time(capture_time_us, "pushVideoFrame", &name)?;
        // In the caller's own layout: the core converts it to the step's RGB
        // in one pass.
        self.reactor.push_step_video_frame(
            &name,
            data,
            width,
            height,
            layout,
            metadata.as_deref(),
            capture_time_us,
        );
        Ok(())
    }

    /// Whether `pushVideoFrame` would refuse a frame of `byteLength` bytes:
    /// throws what it would throw, and buffers nothing. The frame's length
    /// rather than its bytes, so a frame is not copied into wasm memory twice.
    #[wasm_bindgen(js_name = checkVideoFrame)]
    pub fn check_video_frame(
        &self,
        name: String,
        byte_length: usize,
        width: u32,
        height: u32,
        format: Option<PixelFormatInput>,
    ) -> Result<(), JsValue> {
        self.video_frame_format(&name, byte_length, width, height, format)
            .map(drop)
    }

    /// Push an encoded video frame on the sendonly video track `name`, its
    /// bytes as they are, sent or buffered as `pushVideoFrame` does.
    ///
    /// * `codec` — `"h264"` (the default; one access unit, Annex B), `"vp8"`,
    ///   `"vp9"` (one frame) or `"av1"` (one temporal unit of OBUs).
    /// * `width`, `height` — the frame it decodes to.
    /// * `metadata`, `captureTimeUs` — as for `pushVideoFrame`, carried with
    ///   the decoded frame.
    /// * `keyframe` — whether the frame is one a decoder can start from.
    ///
    /// The runtime decodes a track's encoded frames as one stream, as they
    /// arrive, so push them in decode order, starting at a keyframe. A pushed
    /// frame that does not decode raises an `input_decode_failed` error event
    /// whose `track` names the track, and the runtime drops the track's frames
    /// up to the next keyframe: `takeInputKeyframeRequest(name)` is then
    /// `true` once. A step whose buffered frames do not decode is refused
    /// (`step_refused`). Encoded and raw pushes to one track keep their push
    /// order. Stepped sessions only; throws on empty data or a zero dimension.
    #[wasm_bindgen(js_name = pushEncodedVideoFrame)]
    #[allow(clippy::too_many_arguments)]
    pub fn push_encoded_video_frame(
        &self,
        name: String,
        codec: Option<EncodedVideoCodecInput>,
        data: &[u8],
        width: u32,
        height: u32,
        metadata: Option<Vec<u8>>,
        capture_time_us: Option<f64>,
        keyframe: Option<bool>,
    ) -> Result<(), JsValue> {
        let (codec, capture_time_us) =
            self.encoded_frame_codec(&name, codec, data.len(), width, height, capture_time_us)?;
        self.reactor.push_step_encoded_video_frame(
            &name,
            step_codec(codec).frame_encoding(),
            data,
            width,
            height,
            metadata.as_deref(),
            capture_time_us,
            keyframe.unwrap_or(false),
        );
        Ok(())
    }

    /// Whether the sendonly video track `name`'s next encoded frame must be a
    /// keyframe, because the runtime could not decode its frames
    /// (`input_decode_failed`) or frames encoded for it were not sent. Asking
    /// clears the mark: the caller about to encode the track's next frame
    /// makes it a keyframe.
    #[wasm_bindgen(js_name = takeInputKeyframeRequest)]
    pub fn take_input_keyframe_request(&self, name: String) -> bool {
        self.reactor.take_input_keyframe_request(&name)
    }

    /// Set the codecs a stepped session prefers for its video step frames,
    /// most preferred first: for every track with `track` absent, or for one
    /// track in place of the session's order. `null`/`undefined` goes back to
    /// the default (H.264, VP9, AV1, VP8 for the session; the session's order
    /// for a track). An empty list for the session turns encoding off, and
    /// every frame travels raw; for one track it is taken as `null`.
    ///
    /// Callable before `connect()` or during the session: it takes effect on
    /// the next connection or reconnect. Each list is filtered by
    /// `setLocalStepCodecs`. Throws on a name that is not a codec.
    #[wasm_bindgen(js_name = setCodecPreference)]
    pub fn set_codec_preference(
        &self,
        codecs: Option<EncodedVideoCodecsInput>,
        track: Option<String>,
    ) -> Result<(), JsValue> {
        let codecs = parse_codecs(codecs.map(JsValue::from), "setCodecPreference")?;
        self.reactor.set_codec_preference(track.as_deref(), codecs);
        Ok(())
    }

    /// Set the codecs this browser can carry step frames in: `encode`, for
    /// the frames pushed on input tracks, and `decode`, for the frames step
    /// results bring on output tracks. Until set, every track is raw. Read on
    /// the next offer, like `setCodecPreference`. Throws on a name that is
    /// not a codec.
    #[wasm_bindgen(js_name = setLocalStepCodecs)]
    pub fn set_local_step_codecs(
        &self,
        encode: EncodedVideoCodecsInput,
        decode: EncodedVideoCodecsInput,
    ) -> Result<(), JsValue> {
        let operation = "setLocalStepCodecs";
        let encode = parse_codecs(Some(encode.into()), operation)?.unwrap_or_default();
        let decode = parse_codecs(Some(decode.into()), operation)?.unwrap_or_default();
        self.reactor
            .set_local_step_codecs(LocalStepCodecs { encode, decode });
        Ok(())
    }

    /// How each mapped track's step frames travel on this connection, as its
    /// SDP answer negotiated them: `{ [track]: "raw" | codec }`. Empty outside
    /// a connected stepped session; a track left out is raw.
    #[wasm_bindgen(js_name = stepFrameEncodings)]
    pub fn step_frame_encodings(&self) -> Result<StepFrameEncodingsOutput, JsValue> {
        let encodings: BTreeMap<String, &str> = self
            .reactor
            .step_frame_encodings()
            .into_iter()
            .map(|(track, encoding)| {
                let name = StepCodec::from_frame_encoding(encoding)
                    .map_or("raw", |codec| encoded_codec(codec).name());
                (track, name)
            })
            .collect();
        cast(&encodings)
    }

    /// Whether `pushEncodedVideoFrame` would refuse a frame of `byteLength`
    /// bytes: throws what it would throw, and buffers nothing. A length, as
    /// for `checkVideoFrame`.
    #[wasm_bindgen(js_name = checkEncodedVideoFrame)]
    pub fn check_encoded_video_frame(
        &self,
        name: String,
        codec: Option<EncodedVideoCodecInput>,
        byte_length: usize,
        width: u32,
        height: u32,
        capture_time_us: Option<f64>,
    ) -> Result<(), JsValue> {
        self.encoded_frame_codec(&name, codec, byte_length, width, height, capture_time_us)
            .map(drop)
    }

    /// Push a block of audio, as `pushVideoFrame` pushes a frame, on the
    /// sendonly track `name`: interleaved signed 16-bit PCM, `channels` samples per frame,
    /// already at the rate the model's track declares (a step's frame carries
    /// no sample rate). Stepped sessions only, as `pushVideoFrame`.
    #[wasm_bindgen(js_name = pushAudioFrame)]
    pub fn push_audio_frame(
        &self,
        name: String,
        samples: &[i16],
        sample_rate: u32,
        channels: u32,
    ) -> Result<(), JsValue> {
        self.check_audio_frame(&name, samples, channels)?;
        self.reactor
            .push_audio_frame(&name, samples, sample_rate, channels);
        Ok(())
    }

    /// Whether `pushAudioFrame` would refuse `samples`: throws what it would
    /// throw, and buffers nothing.
    #[wasm_bindgen(js_name = checkAudioFrame)]
    pub fn check_audio_frame(
        &self,
        name: &str,
        samples: &[i16],
        channels: u32,
    ) -> Result<(), JsValue> {
        self.ensure_pushable("pushAudioFrame", name, SessionTrackKind::Audio)?;
        if channels == 0 || !samples.len().is_multiple_of(channels as usize) {
            return Err(invalid(&format!(
                "pushAudioFrame('{name}'): {} samples do not divide into {channels} channels",
                samples.len()
            )));
        }
        Ok(())
    }

    /// Drop every frame still buffered for the next step. Frames already sent
    /// to the runtime are not recalled.
    #[wasm_bindgen(js_name = clearStepInputs)]
    pub fn clear_step_inputs(&self) {
        self.reactor.clear_step_inputs();
    }

    // ── Streams ───────────────────────────────────────────────────────────────

    /// Open a stream on the input track `name`: a run of frames with a start
    /// and an end, sent on the data channel as fast as the caller has them.
    /// Sends nothing until the first write, and needs no `publishTrack`.
    /// Throws `INVALID_STATE` when the session is not ready, `name` is not
    /// one of its input tracks, or the runtime takes no streams on it
    /// (reactor-runtime 3.13.0 or later takes them). Experimental: may change
    /// in a minor release.
    #[wasm_bindgen(js_name = openStream)]
    pub fn open_stream(&self, name: String) -> Result<StreamHandle, JsValue> {
        self.reactor
            .open_stream(&name)
            .map(|stream| StreamHandle { stream })
            .map_err(|e| error_value(&e.details(Some("openStream"))))
    }

    // ── Recording ─────────────────────────────────────────────────────────────

    /// Capture the last `durationSeconds` of the session.
    #[wasm_bindgen(js_name = requestClip)]
    pub async fn request_clip(&self, duration_seconds: f64) -> Result<ClipOutput, JsValue> {
        let clip = self
            .reactor
            .request_clip(duration_seconds)
            .await
            .map_err(|e| error_value(&e.details(Some("requestClip"))))?;
        cast(&clip)
    }

    /// Capture the session in full.
    #[wasm_bindgen(js_name = requestRecording)]
    pub async fn request_recording(&self) -> Result<ClipOutput, JsValue> {
        let clip = self
            .reactor
            .request_recording()
            .await
            .map_err(|e| error_value(&e.details(Some("requestRecording"))))?;
        cast(&clip)
    }

    // ── Stats ─────────────────────────────────────────────────────────────────

    /// Report a batch of client-observed WebRTC quality readings to the runtime.
    ///
    /// Fire-and-forget, like the automatic heartbeat: this returns once the
    /// frame is handed to the control channel, not once the runtime has
    /// processed it. The runtime attaches this connection's own session and
    /// connection identity to the batch — nothing here needs to (or can)
    /// carry that itself. `connectionStat` carries the connection-wide
    /// readings and is normally present on every batch.
    #[wasm_bindgen(js_name = sendClientStats)]
    pub fn send_client_stats(
        &self,
        track_stats: ClientTrackStatsInput,
        connection_stat: ClientConnectionStatInput,
    ) -> Result<(), JsValue> {
        let track_stats: Vec<ClientTrackStatJson> =
            from_optional(Some(track_stats), "client track stats")?;
        let track_stats = track_stats
            .into_iter()
            .map(ClientTrackStat::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| invalid(&e))?;
        let connection_stat: Option<ClientConnectionStatJson> =
            from_optional(Some(connection_stat), "client connection stat")?;
        // What the browser client runs on, which this side knows and the
        // page does not need to pass. It goes on every batch, so a caller
        // that passes no connection reading still gets one carrying it.
        let connection_stat = connection_stat.unwrap_or_else(|| ClientConnectionStatJson {
            timestamp: js_sys::Date::now() as i64,
            metrics: Default::default(),
        });
        let connection_stat = Some(ClientConnectionStat {
            environment: Some(self.reactor.client_environment()),
            ..ClientConnectionStat::from(connection_stat)
        });
        self.reactor
            .client_stats(track_stats, connection_stat)
            .map_err(|e| error_value(&e.details(Some("sendClientStats"))))
    }

    // ── Uploads ───────────────────────────────────────────────────────────────

    /// Upload a `File` or `Blob` to the session's object store and resolve with
    /// a `FileRef` to pass in a command's `uploads`.
    ///
    /// `name` overrides the file name; a `Blob` has none, so it needs one.
    #[wasm_bindgen(js_name = uploadFile)]
    pub async fn upload_file(
        &self,
        file: web_sys::Blob,
        name: Option<String>,
    ) -> Result<FileRefOutput, JsValue> {
        let name = name.unwrap_or_else(|| {
            file.dyn_ref::<web_sys::File>()
                .map(|file| file.name())
                .unwrap_or_else(|| "upload".to_string())
        });
        let mime_type = match file.type_() {
            mime if mime.is_empty() => "application/octet-stream".to_string(),
            mime => mime,
        };
        let buffer = JsFuture::from(file.array_buffer()).await.map_err(|e| {
            invalid(&format!(
                "could not read the file: {}",
                crate::http::describe(&e)
            ))
        })?;
        let bytes = js_sys::Uint8Array::new(&buffer).to_vec();

        let file_ref = self
            .reactor
            .upload_file(&name, &mime_type, bytes)
            .await
            .map_err(|e| error_value(&e.details(Some("uploadFile"))))?;
        cast(&file_ref)
    }

    // ── Introspection ─────────────────────────────────────────────────────────

    /// `"disconnected"` | `"connecting"` | `"waiting"` | `"ready"`.
    pub fn status(&self) -> Status {
        JsValue::from_str(self.reactor.status().as_str()).unchecked_into()
    }

    /// The current session id, or `undefined`.
    #[wasm_bindgen(js_name = sessionId)]
    pub fn session_id(&self) -> Option<String> {
        self.reactor.session_id()
    }

    /// The session resource from the coordinator, or `undefined` when
    /// disconnected: model, cluster, server info, selected transport.
    #[wasm_bindgen(js_name = sessionInfo)]
    pub fn session_info(&self) -> Result<SessionInfoOutput, JsValue> {
        cast(&self.reactor.session_info())
    }

    /// The runtime's capabilities, or `undefined` before they arrive.
    pub fn capabilities(&self) -> Result<CapabilitiesOutput, JsValue> {
        cast(&self.reactor.capabilities())
    }

    /// The last error, in the shape the `onError` listener receives.
    #[wasm_bindgen(js_name = lastError)]
    pub fn last_error(&self) -> Result<ReactorErrorOutput, JsValue> {
        cast(&self.reactor.last_error())
    }

    // ── Browser handles ───────────────────────────────────────────────────────

    /// The live `RTCPeerConnection` — for `getStats()`, or anything else the
    /// binding does not wrap. `undefined` before the first connect.
    #[wasm_bindgen(js_name = getPeerConnection)]
    pub fn get_peer_connection(&self) -> Option<web_sys::RtcPeerConnection> {
        self.peer.peer_connection()
    }

    /// A received track by its SDP mid, as reported by `onTrackReceived`.
    #[wasm_bindgen(js_name = getTrackByMid)]
    pub fn get_track_by_mid(&self, mid: String) -> Option<web_sys::MediaStreamTrack> {
        self.peer.received_track(&mid).map(|entry| entry.track)
    }

    /// The `MediaStream` a received track arrived on — what a `<video>` or
    /// `<audio>` element's `srcObject` wants.
    #[wasm_bindgen(js_name = getStreamByMid)]
    pub fn get_stream_by_mid(&self, mid: String) -> Option<web_sys::MediaStream> {
        self.peer.received_track(&mid).map(|entry| entry.stream)
    }

    /// A received track by its declared name.
    ///
    /// Useful when the track arrived before the listener was registered — a
    /// component that mounts mid-connect misses the event but not the track.
    #[wasm_bindgen(js_name = getTrackByName)]
    pub fn get_track_by_name(&self, name: String) -> Option<web_sys::MediaStreamTrack> {
        self.get_track_by_mid(self.mid_of(&name)?)
    }

    /// The stream of a received track, by declared name.
    #[wasm_bindgen(js_name = getStreamByName)]
    pub fn get_stream_by_name(&self, name: String) -> Option<web_sys::MediaStream> {
        self.get_stream_by_mid(self.mid_of(&name)?)
    }

    // ── Events ────────────────────────────────────────────────────────────────

    /// `(status: string) => void`
    #[wasm_bindgen(js_name = onStatusChanged)]
    pub fn on_status_changed(&self, listener: StatusListener) {
        self.callbacks.borrow_mut().status_changed = Some(listener.unchecked_into());
    }

    /// `(sessionId: string | undefined) => void`
    #[wasm_bindgen(js_name = onSessionIdChanged)]
    pub fn on_session_id_changed(&self, listener: SessionIdListener) {
        self.callbacks.borrow_mut().session_id_changed = Some(listener.unchecked_into());
    }

    /// `(message: { type, data }) => void` — application messages from the model.
    #[wasm_bindgen(js_name = onMessage)]
    pub fn on_message(&self, listener: MessageListener) {
        self.callbacks.borrow_mut().message = Some(listener.unchecked_into());
    }

    /// `(message: { type, data }) => void` — platform messages: moderation,
    /// recording lifecycle, and the rest of the runtime's own traffic.
    #[wasm_bindgen(js_name = onRuntimeMessage)]
    pub fn on_runtime_message(&self, listener: MessageListener) {
        self.callbacks.borrow_mut().runtime_message = Some(listener.unchecked_into());
    }

    /// `(name: string, mid: string | undefined) => void` — a remote track
    /// arrived. Fetch the media with `getTrackByMid` / `getStreamByMid`.
    #[wasm_bindgen(js_name = onTrackReceived)]
    pub fn on_track_received(&self, listener: TrackListener) {
        self.callbacks.borrow_mut().track_received = Some(listener.unchecked_into());
    }

    /// `(error: { code, message, recoverable, timestampMs, status?, operation?,
    /// retryAfterMs? }) => void`
    #[wasm_bindgen(js_name = onError)]
    pub fn on_error(&self, listener: ErrorListener) {
        self.callbacks.borrow_mut().error = Some(listener.unchecked_into());
    }

    /// `(capabilities: { protocolVersion, tracks, commands? }) => void`
    #[wasm_bindgen(js_name = onCapabilitiesReceived)]
    pub fn on_capabilities_received(&self, listener: CapabilitiesListener) {
        self.callbacks.borrow_mut().capabilities_received = Some(listener.unchecked_into());
    }
}

impl ReactorClient {
    /// Keep the session alive for as long as it is ready. The core's loop exits
    /// on its own when the connection ends or another connect starts, so this is
    /// spawn-and-forget rather than something to cancel.
    fn start_heartbeat(&self) {
        let reactor = self.reactor.clone();
        spawn_until_shutdown(self.shutdown.clone(), async move {
            reactor.run_heartbeat().await
        });
    }

    /// Refuse a frame push the core would otherwise drop with only a log
    /// line: outside a stepped session, or — once the runtime has declared
    /// its tracks — onto a name that is not a sendonly track of that kind.
    /// `pushVideoFrame`'s checks, of a frame `byte_length` bytes long: its
    /// layout, once the track and the size pass.
    fn video_frame_format(
        &self,
        name: &str,
        byte_length: usize,
        width: u32,
        height: u32,
        format: Option<PixelFormatInput>,
    ) -> Result<PixelFormat, JsValue> {
        const OPERATION: &str = "pushVideoFrame";
        self.ensure_pushable(OPERATION, name, SessionTrackKind::Video)?;
        let format =
            PixelFormat::parse(format.and_then(|f| JsValue::from(f).as_string()).as_deref())
                .map_err(|e| invalid(&format!("{OPERATION}('{name}'): {e}")))?;
        check_size(byte_length, width, height, format)
            .map_err(|e| invalid(&format!("{OPERATION}('{name}'): {e}")))?;
        Ok(format)
    }

    /// `pushEncodedVideoFrame`'s checks, of a frame `byte_length` bytes long:
    /// its codec and capture time, once the track and the size pass.
    fn encoded_frame_codec(
        &self,
        name: &str,
        codec: Option<EncodedVideoCodecInput>,
        byte_length: usize,
        width: u32,
        height: u32,
        capture_time_us: Option<f64>,
    ) -> Result<(EncodedCodec, Option<i64>), JsValue> {
        const OPERATION: &str = "pushEncodedVideoFrame";
        self.ensure_pushable(OPERATION, name, SessionTrackKind::Video)?;
        let codec =
            EncodedCodec::parse(codec.and_then(|c| JsValue::from(c).as_string()).as_deref())
                .map_err(|e| invalid(&format!("{OPERATION}('{name}'): {e}")))?;
        check_encoded(byte_length, width, height)
            .map_err(|e| invalid(&format!("{OPERATION}('{name}'): {e}")))?;
        Ok((codec, capture_time(capture_time_us, OPERATION, name)?))
    }

    fn ensure_pushable(
        &self,
        operation: &str,
        name: &str,
        kind: SessionTrackKind,
    ) -> Result<(), JsValue> {
        if !self.stepped {
            return Err(invalid(&format!(
                "{operation}('{name}') needs a session created with generation: \"stepped\"; \
                 a streamed session sends media from a MediaStreamTrack given to publishTrack"
            )));
        }
        let tracks = self.reactor.tracks();
        if tracks.is_empty() {
            return Ok(());
        }
        match tracks.iter().find(|t| t.name == name) {
            Some(t) if t.direction == SessionTrackDirection::Sendonly && t.kind == kind => Ok(()),
            Some(t) => Err(invalid(&format!(
                "{operation}('{name}'): '{name}' is a {} {} track, not a sendonly {} one",
                t.direction.as_str(),
                track_kind_name(t.kind),
                track_kind_name(kind),
            ))),
            None => Err(invalid(&format!(
                "{operation}('{name}'): the model declares no track named '{name}'"
            ))),
        }
    }

    fn mid_of(&self, name: &str) -> Option<String> {
        self.reactor
            .track_mapping()
            .into_iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.mid)
    }
}

impl Drop for ReactorClient {
    fn drop(&mut self) {
        // Ends the pump, the dispatcher and the heartbeat. Without it they keep
        // the reactor — and the transport, the listeners and the token source
        // with it — alive for the lifetime of the page.
        drop(self.shutdown_tx.take());
        // A freed client must also stop decoding media. Ending the *session* is
        // still `disconnect()`'s job, which a holder should call first: tearing
        // down a session because a handle was garbage collected would be a
        // surprising thing for a free() to do over the network.
        let peer = self.peer.clone();
        spawn_local(async move {
            let _ = peer.close().await;
        });
    }
}

// ── Event dispatch ────────────────────────────────────────────────────────────

fn dispatch(callbacks: &SharedCallbacks, event: ReactorEvent) {
    // Snapshot the listener, then release the borrow: a listener is free to
    // register another one (or to call back into the client) while it runs.
    let callback = {
        let callbacks = callbacks.borrow();
        match &event {
            ReactorEvent::StatusChanged(_) => callbacks.status_changed.clone(),
            ReactorEvent::SessionIdChanged(_) => callbacks.session_id_changed.clone(),
            ReactorEvent::Message(_) => callbacks.message.clone(),
            ReactorEvent::RuntimeMessage(_) => callbacks.runtime_message.clone(),
            ReactorEvent::TrackReceived { .. } => callbacks.track_received.clone(),
            ReactorEvent::Error(_) => callbacks.error.clone(),
            ReactorEvent::CapabilitiesReceived(_) => callbacks.capabilities_received.clone(),
        }
    };
    if callback.is_none() {
        return;
    }

    match event {
        ReactorEvent::StatusChanged(status) => {
            call(&callback, &[JsValue::from_str(status.as_str())]);
        }
        ReactorEvent::SessionIdChanged(session_id) => {
            call(&callback, &[optional_string(session_id)]);
        }
        ReactorEvent::Message(message) | ReactorEvent::RuntimeMessage(message) => {
            if let Ok(value) = to_js(&message) {
                call(&callback, &[value]);
            }
        }
        ReactorEvent::TrackReceived { name, mid } => {
            call(&callback, &[JsValue::from_str(&name), optional_string(mid)]);
        }
        ReactorEvent::Error(error) => {
            if let Ok(value) = to_js(&error) {
                call(&callback, &[value]);
            }
        }
        ReactorEvent::CapabilitiesReceived(capabilities) => {
            if let Ok(value) = to_js(&capabilities) {
                call(&callback, &[value]);
            }
        }
    }
}

fn track_kind_name(kind: SessionTrackKind) -> &'static str {
    match kind {
        SessionTrackKind::Video => "video",
        SessionTrackKind::Audio => "audio",
    }
}

// ── Conversions ───────────────────────────────────────────────────────────────

/// Serialize a core type into a plain JS object.
///
/// `Serializer::json_compatible` matters: the default emits ES `Map`s for maps,
/// which is not what an app that does `JSON.stringify(message)` or reads
/// `clip.playlistUrl` expects.
fn to_js<T: serde::Serialize + ?Sized>(value: &T) -> Result<JsValue, JsValue> {
    value
        .serialize(&serde_wasm_bindgen::Serializer::json_compatible())
        .map_err(|e| invalid(&e.to_string()))
}

/// The core's codec for one JS names.
fn step_codec(codec: EncodedCodec) -> StepCodec {
    match codec {
        EncodedCodec::H264 => StepCodec::H264,
        EncodedCodec::Vp8 => StepCodec::Vp8,
        EncodedCodec::Vp9 => StepCodec::Vp9,
        EncodedCodec::Av1 => StepCodec::Av1,
    }
}

/// The JS name of the core's `codec`.
fn encoded_codec(codec: StepCodec) -> EncodedCodec {
    match codec {
        StepCodec::H264 => EncodedCodec::H264,
        StepCodec::Vp8 => EncodedCodec::Vp8,
        StepCodec::Vp9 => EncodedCodec::Vp9,
        StepCodec::Av1 => EncodedCodec::Av1,
    }
}

/// A JS array of codec names, in order, or `None` for `null`/`undefined`.
/// Throws, naming `operation`, on anything else or an unknown name.
fn parse_codecs(
    value: Option<JsValue>,
    operation: &str,
) -> Result<Option<Vec<StepCodec>>, JsValue> {
    let Some(value) = value.filter(|v| !v.is_null() && !v.is_undefined()) else {
        return Ok(None);
    };
    let names: Vec<String> = serde_wasm_bindgen::from_value(value).map_err(|e| {
        invalid(&format!(
            "{operation}: expected an array of codec names: {e}"
        ))
    })?;
    names
        .iter()
        .map(|name| {
            EncodedCodec::parse(Some(name))
                .map(step_codec)
                .map_err(|e| invalid(&format!("{operation}: {e}")))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Serialize a core type into the TypeScript type the signature promises.
fn cast<T: serde::Serialize + ?Sized, R: JsCast>(value: &T) -> Result<R, JsValue> {
    to_js(value).map(JsCast::unchecked_from_js)
}

/// The JSON shape of one `ClientTrackStat` array entry, exactly as the
/// `ClientTrackStat` TypeScript interface declares it (camelCase). `kind`/
/// `direction` reuse the same session-level enums `TrackCapability` already
/// exposes to JS as `"video"`/`"audio"` and `"recvonly"`/`"sendonly"` — same
/// vocabulary, so one conversion serves both.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClientTrackStatJson {
    timestamp: i64,
    track_name: String,
    kind: SessionTrackKind,
    direction: SessionTrackDirection,
    codec: String,
    paused: bool,
    metrics: std::collections::HashMap<String, f64>,
    /// Optional, so a caller that has no stage times sends none.
    #[serde(default)]
    frame_stages: Vec<FrameStageJson>,
    /// Optional: the browser's `encoderImplementation` or
    /// `decoderImplementation` for a video track.
    #[serde(default)]
    codec_implementation: Option<String>,
    /// Optional: the browser's `powerEfficientEncoder` or
    /// `powerEfficientDecoder` for a video track.
    #[serde(default)]
    hardware_codec: Option<bool>,
}

/// The JSON shape of `FrameStage`, as its TypeScript interface declares it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FrameStageJson {
    name: String,
    total_ms: f64,
    frames: u64,
}

impl TryFrom<ClientTrackStatJson> for ClientTrackStat {
    type Error = String;

    fn try_from(stat: ClientTrackStatJson) -> Result<Self, Self::Error> {
        let kind = match stat.kind {
            SessionTrackKind::Video => TrackKind::Video,
            SessionTrackKind::Audio => TrackKind::Audio,
        };
        let direction = match stat.direction {
            SessionTrackDirection::Recvonly => TrackDirection::Recvonly,
            SessionTrackDirection::Sendonly => TrackDirection::Sendonly,
        };
        let codec = client_track_codec(stat.kind, &stat.codec)?;
        Ok(ClientTrackStat {
            timestamp: stat.timestamp,
            track_name: stat.track_name,
            kind: kind as i32,
            direction: direction as i32,
            codec: Some(codec),
            paused: stat.paused,
            metrics: stat.metrics,
            frame_stages: stage_times(stat.frame_stages),
            // Only a video track has a codec implementation.
            codec_implementation: if kind == TrackKind::Video {
                // A browser can name a composite encoder at length; cut, not
                // refused with the whole reading.
                bounded_name(&stat.codec_implementation.unwrap_or_default())
            } else {
                String::new()
            },
            hardware_codec: if kind == TrackKind::Video {
                stat.hardware_codec
            } else {
                None
            },
        })
    }
}

/// The stages a caller passed, keeping only those the wire allows: a name, at
/// least one frame, and a time that is a finite number, never negative.
fn stage_times(stages: Vec<FrameStageJson>) -> Vec<FrameStage> {
    stages
        .into_iter()
        .filter(|s| !s.name.is_empty() && s.frames > 0)
        .filter(|s| s.total_ms.is_finite() && s.total_ms >= 0.0)
        .map(|s| FrameStage {
            name: s.name,
            total_ms: s.total_ms,
            frames: s.frames,
            part_of: String::new(),
        })
        .collect()
}

/// The JSON shape of `ClientConnectionStat`, exactly as its TypeScript
/// interface declares it (camelCase).
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ClientConnectionStatJson {
    timestamp: i64,
    metrics: std::collections::HashMap<String, f64>,
}

impl From<ClientConnectionStatJson> for ClientConnectionStat {
    fn from(stat: ClientConnectionStatJson) -> Self {
        ClientConnectionStat {
            timestamp: stat.timestamp,
            metrics: stat.metrics,
            environment: None,
            // The browser's data channel exposes no per-message timing.
            message_stages: Vec::new(),
        }
    }
}

/// Deserialize an optional JS argument, treating `null`/`undefined` as absent.
/// `step()`'s `state` and `commands` as the core takes them, or why they
/// cannot be: what `step` and `checkStep` both read them with.
fn step_input(
    state: Option<StepStateInput>,
    commands: Option<StepCommandsInput>,
) -> Result<(serde_json::Value, Vec<StepCommand>), JsValue> {
    let state: serde_json::Value = match state.map(JsValue::from).filter(|v| !v.is_null()) {
        Some(state) => serde_wasm_bindgen::from_value(state)
            .map_err(|e| invalid(&format!("step state: {e}")))?,
        None => serde_json::Value::Null,
    };
    let commands: Vec<StepCommandJson> = from_optional(commands, "step commands")?;
    Ok((state, commands.into_iter().map(StepCommand::from).collect()))
}

fn from_optional<T: serde::de::DeserializeOwned + Default, V: Into<JsValue>>(
    value: Option<V>,
    what: &str,
) -> Result<T, JsValue> {
    let Some(value) = value.map(Into::into).filter(|v| !v.is_null()) else {
        return Ok(T::default());
    };
    serde_wasm_bindgen::from_value(value).map_err(|e| invalid(&format!("{what}: {e}")))
}

fn optional_string(value: Option<String>) -> JsValue {
    value.map(JsValue::from).unwrap_or(JsValue::UNDEFINED)
}

/// A rejected call, as a JS `Error` that also carries the core's error details.
///
/// A message alone would force the SDK back to matching on text, which is what
/// the core's typed codes exist to end. So the thrown error is stamped into a
/// full `ReactorError` — the same type, with the same field names, that the
/// `onError` event delivers, `timestamp_ms` included — and a caller can handle
/// both through one code path.
fn error_value(details: &ErrorDetails) -> JsValue {
    let error = js_sys::Error::new(&details.message);
    error.set_name("ReactorError");
    let record = ReactorError {
        details: details.clone(),
        timestamp_ms: js_sys::Date::now(),
    };
    if let Ok(serialized) = to_js(&record) {
        if let Some(serialized) = serialized.dyn_ref::<js_sys::Object>() {
            let _ = js_sys::Object::assign(error.unchecked_ref(), serialized);
        }
    }
    error.into()
}

/// A stream on one input track, from `ReactorClient.openStream`: see the
/// core's `InputStream`. Every call is synchronous: a write hands its frames
/// to the data channel and returns, or throws and sends nothing. `free()`
/// releases it, ending a stream that sent frames and has not ended.
/// Experimental: may change in a minor release.
#[wasm_bindgen]
pub struct StreamHandle {
    stream: InputStream,
}

#[wasm_bindgen]
impl StreamHandle {
    /// The stream's id, as the model reads it in each frame's metadata and as
    /// a `stream_refused` error names it.
    pub fn id(&self) -> String {
        self.stream.id().to_string()
    }

    /// The input track the stream feeds.
    #[wasm_bindgen(js_name = trackName)]
    pub fn track_name(&self) -> String {
        self.stream.track_name().to_string()
    }

    /// Send interleaved signed 16-bit PCM, `channels` samples per frame, at
    /// `sampleRate`: 8000 to 192000 Hz with 1 to 8 channels, and the same as
    /// the stream's first write. Audio larger than one data-channel message
    /// goes out as several.
    #[wasm_bindgen(js_name = writeAudio)]
    pub fn write_audio(
        &self,
        samples: &[i16],
        sample_rate: u32,
        channels: u32,
    ) -> Result<(), JsValue> {
        self.stream
            .write_audio(samples, sample_rate, channels)
            .map_err(|e| error_value(&e.details(Some("writeStream"))))
    }

    /// Send one picture of `width * height` pixels in `format` (`"rgba"`, the
    /// default, `"rgb"` or `"bgra"`), stamped with `captureTimeUs` when
    /// given. It travels as RGB in one data-channel message, and throws
    /// `MESSAGE_TOO_LARGE` when it does not fit.
    #[wasm_bindgen(js_name = writeVideo)]
    pub fn write_video(
        &self,
        data: &[u8],
        width: u32,
        height: u32,
        format: Option<PixelFormatInput>,
        capture_time_us: Option<f64>,
    ) -> Result<(), JsValue> {
        const OPERATION: &str = "writeStream";
        let track = self.stream.track_name();
        let format =
            PixelFormat::parse(format.and_then(|f| JsValue::from(f).as_string()).as_deref())
                .map_err(|e| invalid(&format!("{OPERATION}('{track}'): {e}")))?;
        check_size(data.len(), width, height, format)
            .map_err(|e| invalid(&format!("{OPERATION}('{track}'): {e}")))?;
        let layout = match format {
            PixelFormat::Rgba => PixelLayout::Rgba,
            PixelFormat::Rgb => PixelLayout::Rgb,
            PixelFormat::Bgra => PixelLayout::Bgra,
        };
        let capture_time_us = capture_time(capture_time_us, OPERATION, track)?;
        self.stream
            .write_video(data, width, height, layout, capture_time_us)
            .map_err(|e| error_value(&e.details(Some(OPERATION))))
    }

    /// End the stream: the model reads its end frame after its last one. A
    /// stream that sent nothing, or has ended, returns and sends nothing.
    pub fn end(&self) -> Result<(), JsValue> {
        self.stream
            .end()
            .map_err(|e| error_value(&e.details(Some("endStream"))))
    }
}

/// A pushed frame's `captureTimeUs`, in whole microseconds.
fn capture_time(us: Option<f64>, operation: &str, name: &str) -> Result<Option<i64>, JsValue> {
    us.map(|us| {
        if us.is_finite() {
            Ok(us.round() as i64)
        } else {
            Err(invalid(&format!(
                "{operation}('{name}'): captureTimeUs must be a finite number"
            )))
        }
    })
    .transpose()
}

/// A caller mistake — bad options, an unreadable file, a listener of the wrong
/// type — rather than a failure of the session.
fn invalid(message: &str) -> JsValue {
    error_value(&CoreError::InvalidState(message.to_string()).details(None))
}

/// Route `log::*` to the browser console, once per module instance.
fn init_logging(level: Option<&str>) {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let level = match level.unwrap_or("warn") {
            "off" => return,
            "error" => log::Level::Error,
            "info" => log::Level::Info,
            "debug" => log::Level::Debug,
            "trace" => log::Level::Trace,
            _ => log::Level::Warn,
        };
        let _ = console_log::init_with_level(level);
    });
}

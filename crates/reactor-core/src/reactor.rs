//! The `Reactor` orchestrator: ties the coordinator client, the signaling
//! client and the host's WebRTC engine together into the session state
//! machine shared by all Reactor SDKs.
//!
//! Threading model: all state lives behind a non-async `std::sync::Mutex`
//! (locks are **never** held across `await`s).  The guard check and the
//! corresponding status update always happen in the **same** lock
//! acquisition so that two concurrent callers cannot both pass the guard.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use futures::channel::{mpsc, oneshot};
use futures::StreamExt;
use serde_json::{json, Value};

use crate::backoff::PollConfig;
use crate::control::ControlCorrelator;
use crate::coordinator::{CoordinatorClient, CoordinatorConfig};
use crate::data::{DataCorrelator, PendingData};
use crate::error::{codes, CoreError, ErrorDetails, ReactorError};
use crate::events::{Dispatcher, ReactorEvent};
use crate::input_stream::{InputStream, StreamRegistry, StreamSend};
use crate::message_stages::{
    self, sort_message_stages, CommandEntry, MessageStageReporter, MessageTimes,
};
use crate::messaging::build_command_payload;
use crate::peer::{PeerConnectionState, PeerEvent, PreparedOffer};
use crate::protocol::recording::message_type;
use crate::protocol::session::{
    Capabilities, ClientInfo, GenerationMode, ModelConfig, SessionResponse, TrackCapability,
    TrackDirection, TrackKind as SessionTrackKind,
};
use crate::protocol::upload::{CreateUploadRequest, FileRef};
use crate::protocol::webrtc::{IceCandidate, IceServer, TrackMappingEntry};
use crate::protocol::wire::struct_convert::struct_to_value;
use crate::protocol::wire::v1::control::control_client_message::Payload as ClientPayload;
use crate::protocol::wire::v1::control::control_server_message::Payload as ServerPayload;
use crate::protocol::wire::v1::data::{data_client_message, data_server_message};
use crate::protocol::wire::v1::platform::TrackKind as WireTrackKind;
use crate::protocol::wire::v1::platform::{
    ClientConnectionStat, ClientEnvironment, ClientStats, ClientTrackStat, FileUploaded,
    FrameStage, Ping, RequestClip, RequestRecording, RequestSchema,
};
use crate::protocol::wire::v1::step::{Frame, FrameEncoding, RequestStep, TrackFrames};
use crate::protocol::wire::v1::track::{PauseTrack, PublishTrack, ResumeTrack, UnpublishTrack};
use crate::recording::{clip_failed_code, clip_from_ready, Clip};
use crate::runtime::timeout;
use crate::signaling::WebRtcSignaling;
use crate::stage_times::{sort_stages, StageTimes, SUBMIT};
use crate::state::ReactorStatus;
use crate::stats::{client_connection_stat, ClientStatsReporter, ConnectionStats, StatsSampler};
use crate::step::{
    build_request_step, encoded_video_frame, may_encode_step_frames, negotiated_encodings,
    negotiates_encoded_step_frames, push_frames_message, pushed_frame, raw_audio_frame,
    raw_video_frame, runtime_takes_pushed_frames, step_output, stepped_offer, CodecPreferences,
    FrameDecoders, LocalStepCodecs, PixelLayout, StepCodec, StepCommand, StepInputs, StepOutput,
    INPUT_DECODE_FAILED,
};
#[cfg(feature = "webrtc-codecs")]
use crate::step::{InputEncoders, PushedPicture};
use crate::{SharedAuth, SharedHttp, SharedPeer, SharedPlatform};

/// The step frame decoders, the codecs to offer and the input encoders of
/// reactor-webrtc's standalone codecs, as many as this process can run, by
/// their capabilities. None, and every track raw, when it can run none.
#[cfg(feature = "webrtc-codecs")]
fn webrtc_step_codecs() -> (FrameDecoders, LocalStepCodecs, Option<InputEncoders>) {
    match reactor_webrtc::codec::VideoCodecs::new() {
        Ok(codecs) => {
            let local = LocalStepCodecs::from_capabilities(&codecs.capabilities());
            let mut decoders = FrameDecoders::default();
            decoders.register_webrtc(&codecs, &local.decode);
            (decoders, local, Some(InputEncoders::new(codecs)))
        }
        Err(error) => {
            log::warn!("no video codecs for step frames, which stay raw: {error}");
            (FrameDecoders::default(), LocalStepCodecs::default(), None)
        }
    }
}

/// Host-supplied platform implementations.
pub struct ReactorDeps {
    pub http: SharedHttp,
    pub auth: SharedAuth,
    pub platform: SharedPlatform,
    pub peer: SharedPeer,
}

/// Static configuration of a [`Reactor`].
#[derive(Debug, Clone)]
pub struct ReactorOptions {
    /// Coordinator base URL, e.g. `https://api.reactor.inc`.
    pub api_url: String,
    pub model_name: String,
    /// Reported in `client_info`; bindings set their own SDK version/type.
    pub sdk_version: String,
    pub sdk_type: String,
    /// Resume all recvonly tracks once connected (default true).
    pub auto_resume_tracks: bool,
    /// Free-form model arguments forwarded on session creation.
    pub extra_args: Option<Value>,
    /// How the session generates: [`GenerationMode::Streamed`] (the default)
    /// over media tracks, or [`GenerationMode::Stepped`], one
    /// [`Reactor::step`] at a time. `connect()` fails with
    /// [`CoreError::GenerationModeMismatch`] when the runtime does not report
    /// starting in the requested mode, and a stepped one with
    /// [`CoreError::ChunkingRequired`] when the data channel did not negotiate
    /// chunking. A connection that adopts the session's mode
    /// ([`ConnectOptions::adopt_session_generation`]) needs no chunking.
    pub generation: GenerationMode,
    /// How long to wait for the transport readiness gate (peer connected +
    /// both channels open) after applying the SDP answer.
    pub ready_timeout: Duration,
    pub control_request_timeout: Duration,
    pub clip_request_timeout: Duration,
    /// How long [`Reactor::step`] waits for a step's result. Covers the whole
    /// step, generation included, so it is far longer than a command's.
    pub step_timeout: Duration,
    pub session_poll: PollConfig,
    pub sdp_poll: PollConfig,
    /// When the caller already knows the model's track list ahead of time,
    /// `connect()` runs `poll_session_ready()` concurrently with building the
    /// SDP offer instead of waiting for the poll to report capabilities
    /// first. If the coordinator's real `capabilities.tracks` disagrees with
    /// this once the poll resolves, `connect()` fails with
    /// [`CoreError::PresetTracksMismatch`] rather than sending a mismatched
    /// offer.
    pub preset_tracks: Option<Vec<TrackCapability>>,
    /// When true, use the local HTTP runtime API (`/start_session` etc.)
    /// instead of the cloud coordinator API.
    pub local: bool,
    /// How often to send a keep-alive ping while the session is ready.
    /// Must stay comfortably under the runtime's own liveness timeout
    /// (`reactor-runtime`'s default `ping_timeout` is 20s, polled every 2s)
    /// — a client that pings less often than the runtime's timeout gets
    /// disconnected between pings no matter when the first one goes out.
    /// Set to `Duration::ZERO` to disable the heartbeat.
    pub heartbeat_interval: Duration,
    /// How often [`Reactor::run_client_stats`] sends a quality batch to the
    /// runtime while the session is ready. Each batch's bitrates cover the
    /// interval since the previous one. Set to `Duration::ZERO` to disable it.
    pub client_stats_interval: Duration,
    /// Stepped mode: hand the frames of an encoded output track up as they
    /// arrived ([`crate::step::PassThroughFrameDecoder`]: the bitstream, the
    /// shape it decodes to, its keyframe mark), for each codec of
    /// [`StepCodec::DEFAULT_ORDER`], rather than decoding them here. For a
    /// host that decodes the tracks' streams with codecs of its own; it then
    /// feeds a decoder per track in the order step results arrive, drops it
    /// when the connection ends, and restarts a track whose decoder lost its
    /// stream itself ([`Reactor::restart_track_stream`]).
    pub pass_encoded_step_frames: bool,
}

impl ReactorOptions {
    pub fn new(api_url: impl Into<String>, model_name: impl Into<String>) -> Self {
        Self {
            api_url: api_url.into(),
            model_name: model_name.into(),
            sdk_version: crate::CORE_VERSION.to_string(),
            sdk_type: crate::DEFAULT_SDK_TYPE.to_string(),
            auto_resume_tracks: true,
            extra_args: None,
            generation: GenerationMode::Streamed,
            ready_timeout: Duration::from_secs(30),
            control_request_timeout: Duration::from_secs(10),
            clip_request_timeout: Duration::from_secs(10),
            step_timeout: Duration::from_secs(300),
            session_poll: PollConfig::session(),
            sdp_poll: PollConfig::sdp(),
            preset_tracks: None,
            local: false,
            heartbeat_interval: Duration::from_secs(10),
            client_stats_interval: Duration::from_secs(5),
            pass_encoded_step_frames: false,
        }
    }
}

/// Per-connect options.
///
/// Non-exhaustive, so a field added later breaks no caller: outside this
/// crate, start from [`ConnectOptions::default`] and set the fields wanted.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ConnectOptions {
    /// Adopt an existing (backend-created) session instead of creating one.
    /// Adopters never terminate the session on disconnect.
    pub session_id: Option<String>,
    /// Use a pre-registered WebRTC connection id instead of registering one.
    pub connection_id: Option<u32>,
    /// Override [`ReactorOptions::auto_resume_tracks`] for this connection.
    /// Sticky: a later `reconnect()` keeps whatever this connect decided,
    /// because a client that deliberately connected with its output tracks
    /// paused does not want them resumed behind its back on a reconnect.
    pub auto_resume_tracks: Option<bool>,
    /// Override the SDP-answer poll attempt limit for this connection (and the
    /// reconnects that follow it).
    pub max_sdp_attempts: Option<u32>,
    /// With [`ConnectOptions::session_id`], take the session's generation
    /// mode as the runtime reports it instead of requiring
    /// [`ReactorOptions::generation`]: for a client that only observes a
    /// session another started, whichever way it runs. Sticky for the
    /// reconnects that follow, like the mode itself.
    pub adopt_session_generation: bool,
}

#[derive(Default)]
struct State {
    status: ReactorStatus,
    session_id: Option<String>,
    /// The session resource as the coordinator last reported it: slim after
    /// creation, fully populated once the runtime accepted it. Kept so a
    /// binding can read the session's model, cluster and server info without
    /// re-fetching what connect() already had in its hands.
    session_info: Option<SessionResponse>,
    created_session: bool,
    connection_id: Option<u32>,
    capabilities: Option<Capabilities>,
    tracks: Vec<TrackCapability>,
    track_mapping: Vec<TrackMappingEntry>,
    last_error: Option<ReactorError>,
    peer_connected: bool,
    data_open: bool,
    control_open: bool,
    ready_gate: Option<oneshot::Sender<()>>,
    ice_buffer: Vec<IceCandidate>,
    ice_gathering_complete: bool,
    ice_final_sent: bool,
    ice_ready: bool,
    paused_tracks: HashSet<String>,
    /// Stepped mode: the encoding each mapped track's step frames take on
    /// this connection, as its SDP answer negotiated them. Empty until the
    /// answer is applied, and cleared with the connection.
    step_frame_encodings: HashMap<String, FrameEncoding>,
    /// Stepped mode: whether this connection's offer and answer both carry
    /// `a=x-reactor-encoded-step-frames`, without which the runtime need not
    /// take `PushFrames`. Cleared with the connection.
    encoded_step_frames: bool,
    closing: bool,
    /// The state `on_peer_connection_state` tore the connection down for, when
    /// `closing` was set by that (a real `Failed`/`Disconnected`/`Closed`
    /// `connectionstatechange`) rather than by a caller's plain `disconnect()`.
    /// Reset alongside `closing` at the start of every `connect()`/
    /// `reconnect()`, so `finish_transport` never reports one connection
    /// attempt's teardown as the cause of a later one's.
    teardown_reason: Option<PeerConnectionState>,
    /// Incremented on every `connect()` / `reconnect()`.  Each `run_heartbeat`
    /// and `run_client_stats` instance captures the epoch at spawn time and
    /// exits when it changes.
    heartbeat_epoch: u64,
    /// When the current `connect()` / `reconnect()` started, epoch ms.
    connect_started_ms: Option<f64>,
    /// From `connect_started_ms` to `Ready`, for the first client-stats batch.
    /// `None` until this connection is ready.
    time_to_connect_ms: Option<f64>,
    /// Effective values for the current connection: the [`ReactorOptions`]
    /// defaults unless the last `connect()` overrode them.
    auto_resume_tracks: bool,
    sdp_max_attempts: u32,
}

/// Order-independent equality for the `preset_tracks` fast path: whether `a`
/// and `b` name the same tracks, regardless of the order either side listed
/// them in.
fn tracks_match(a: &[TrackCapability], b: &[TrackCapability]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    // True multiset equality, not "every item in `a` is present somewhere in
    // `b`" — that weaker check would let a preset with a duplicate name (e.g.
    // `[A, A]`) match real tracks `[A, B]`, since both `A`s independently find
    // a match in `b` while `B` goes unrepresented.
    //
    // `streams` is left out: it says what the runtime supports, not which
    // tracks the model declares, so a preset written without it still matches.
    let same = |x: &TrackCapability, y: &TrackCapability| {
        x.name == y.name && x.kind == y.kind && x.direction == y.direction
    };
    let mut remaining: Vec<&TrackCapability> = b.iter().collect();
    for track in a {
        match remaining
            .iter()
            .position(|candidate| same(candidate, track))
        {
            Some(index) => {
                remaining.swap_remove(index);
            }
            None => return false,
        }
    }
    true
}

/// Whether the runtime started `session` in the `requested` generation mode.
///
/// A runtime that supports the mode echoes it as the descriptor's top-level
/// `generation`; one that does not ignores the request and echoes nothing,
/// which for a stepped request is the failure this exists to catch — the
/// session would otherwise stream while the client waits for steps. A
/// streamed request accepts silence (every runtime before the mode existed)
/// but not an echo of a different mode, as when adopting a stepped session.
fn check_generation(requested: GenerationMode, session: &SessionResponse) -> Result<(), CoreError> {
    let echoed = session.generation();
    let matches = match echoed {
        Some(mode) => mode == requested.as_str(),
        None => requested == GenerationMode::Streamed,
    };
    if matches {
        Ok(())
    } else {
        Err(CoreError::GenerationModeMismatch {
            requested,
            echoed: echoed.map(str::to_string),
        })
    }
}

thread_local! {
    /// The error events each [`Reactor`] raised on this thread while it held
    /// its step input locks, keyed by the reactor's address, to dispatch once
    /// it released them ([`Reactor::deferring_events`]).
    static DEFERRED_EVENTS: std::cell::RefCell<Vec<(usize, Vec<ReactorEvent>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The generation mode `session` reports, for a connection that adopts it:
/// no echo is a runtime from before the mode existed, so streamed.
///
/// # Errors
///
/// [`CoreError::UnsupportedSessionGeneration`] for a mode this client does
/// not know.
fn session_generation(session: &SessionResponse) -> Result<GenerationMode, CoreError> {
    match session.generation() {
        None => Ok(GenerationMode::Streamed),
        Some(mode) if mode == GenerationMode::Streamed.as_str() => Ok(GenerationMode::Streamed),
        Some(mode) if mode == GenerationMode::Stepped.as_str() => Ok(GenerationMode::Stepped),
        Some(other) => Err(CoreError::UnsupportedSessionGeneration {
            echoed: other.to_string(),
        }),
    }
}

/// A step [`Reactor::begin_step`] checked, gave its input frames and wrote
/// to the data channel (or failed to), for [`Reactor::send_step`] to await.
/// Always hand it to `send_step`: that is what forgets the request once its
/// caller goes away.
pub struct StepRequest(Result<PendingData, CoreError>);

/// The Reactor client core. See the crate docs for the host contract.
pub struct Reactor {
    coordinator: CoordinatorClient,
    http: SharedHttp,
    auth: SharedAuth,
    platform: SharedPlatform,
    peer: SharedPeer,
    options: ReactorOptions,
    /// The generation mode of the current connection: [`ReactorOptions::
    /// generation`] unless the last `connect()` adopted the session's own.
    /// A lock of its own, so it is read under the state's.
    generation: Mutex<GenerationMode>,
    /// Whether the last `connect()` adopted the session's generation mode
    /// ([`ConnectOptions::adopt_session_generation`]): a client that only
    /// observes, sends no steps and so needs no data-channel chunking. Sticky
    /// for the reconnects that follow, like the mode itself.
    adopted_generation: std::sync::atomic::AtomicBool,
    /// Held to read by a frame push bound to a connection
    /// ([`Reactor::push_video_frame_of`], [`Reactor::push_video_frame_timed`])
    /// for the whole handoff, to the transport or to the next step's inputs,
    /// and to write while a new connection begins: a push of the connection
    /// before is through, or refused, before the next one starts.
    push_gate: RwLock<()>,
    /// The streams opened on this client, so a refusal from the runtime
    /// reaches the handle of the stream it names.
    streams: Arc<StreamRegistry>,
    dispatcher: Dispatcher,
    control: ControlCorrelator,
    data: DataCorrelator,
    state: Mutex<State>,
    /// Coalescing wake for [`Self::run_ice_flush`]: at most one signal is
    /// ever pending, which is enough because every wake drains the whole
    /// candidate buffer. Sent through this one sender rather than a clone: a
    /// `futures` channel gives every sender a slot of its own, so a fresh
    /// clone per candidate would queue one wake each instead of collapsing a
    /// burst into one.
    ice_flush_tx: Mutex<mpsc::Sender<()>>,
    ice_flush_rx: Mutex<Option<mpsc::Receiver<()>>>,
    /// Holds the previous stats sample, so `get_stats` can answer with rates.
    stats: StatsSampler,
    /// The stages the SDK times itself, reported with the client stats.
    stage_times: Arc<StageTimes>,
    /// Stepped mode: input frames pushed and not sent yet, per track.
    step_inputs: StepInputs,
    /// Stepped mode: held across one push's buffering or sending, so a drain
    /// of the buffered frames and a push from another thread cannot interleave
    /// and reorder a track's frames.
    push_lock: Mutex<()>,
    /// Stepped mode: how a step result's frames are decoded, per encoding.
    frame_decoders: FrameDecoders,
    /// Held while a pause or resume is sent and recorded in
    /// `paused_tracks`, and while a lost stream is restarted, so a restart
    /// reads the state the caller's last message gave the runtime.
    track_control: Mutex<()>,
    /// Stepped mode: the codecs the next offer prefers for step frames.
    codec_preferences: Mutex<CodecPreferences>,
    /// Stepped mode: the codecs this side can encode and decode step frames
    /// in, which filter the preferences. None until the host sets them.
    local_step_codecs: Mutex<LocalStepCodecs>,
    /// Stepped mode: the encoder of each input video track whose step frames
    /// a connection negotiated in a codec. `None` when this process has no
    /// standalone codecs.
    #[cfg(feature = "webrtc-codecs")]
    input_encoders: Option<InputEncoders>,
    /// The data-channel stages the SDK times itself, reported likewise.
    message_times: MessageTimes,
}

/// A command's timing until it is built, for [`Reactor::data_request`] to
/// count once the data channel took it.
struct CommandTiming {
    /// The connection the command's timing belongs to.
    generation: u64,
    /// When the command was built, on the monotonic clock.
    built_ms: f64,
    /// The stages timed until then, and their milliseconds.
    stages: Vec<(&'static str, f64)>,
}

/// Forgets a data request when dropped, so a caller that stops awaiting it
/// (in a `select!` or a `timeout`) leaves nothing behind, even when the reply
/// already resolved it.
struct ForgetOnDrop<'a> {
    data: &'a DataCorrelator,
    request_id: String,
}

impl Drop for ForgetOnDrop<'_> {
    fn drop(&mut self) {
        self.data.cancel(&self.request_id);
    }
}

impl Reactor {
    pub fn new(deps: ReactorDeps, options: ReactorOptions) -> Self {
        let client_info = ClientInfo {
            sdk_version: options.sdk_version.clone(),
            sdk_type: options.sdk_type.clone(),
        };
        let coordinator = CoordinatorClient::new(
            deps.http.clone(),
            deps.auth.clone(),
            deps.platform.clone(),
            CoordinatorConfig {
                api_url: options.api_url.clone(),
                model: ModelConfig {
                    name: options.model_name.clone(),
                    version: None,
                },
                client_info,
                extra_args: options.extra_args.clone(),
                generation: options.generation,
                poll: options.session_poll,
                local: options.local,
            },
        );
        // Capacity 0 plus the one sender's own slot: one pending wake.
        let (ice_flush_tx, ice_flush_rx) = mpsc::channel(0);
        #[cfg(feature = "webrtc-codecs")]
        let (frame_decoders, local_step_codecs, input_encoders) = webrtc_step_codecs();
        #[cfg(not(feature = "webrtc-codecs"))]
        let (mut frame_decoders, local_step_codecs) =
            (FrameDecoders::default(), LocalStepCodecs::default());
        #[cfg(feature = "webrtc-codecs")]
        let mut frame_decoders = frame_decoders;
        if options.pass_encoded_step_frames {
            frame_decoders.register_pass_through(&StepCodec::DEFAULT_ORDER);
        }
        Self {
            coordinator,
            http: deps.http,
            auth: deps.auth,
            platform: deps.platform,
            peer: deps.peer,
            dispatcher: Dispatcher::new(),
            control: ControlCorrelator::new(),
            data: DataCorrelator::new(),
            ice_flush_tx: Mutex::new(ice_flush_tx),
            ice_flush_rx: Mutex::new(Some(ice_flush_rx)),
            stats: StatsSampler::new(),
            stage_times: Arc::new(StageTimes::new()),
            step_inputs: StepInputs::new(),
            push_lock: Mutex::new(()),
            frame_decoders,
            track_control: Mutex::new(()),
            codec_preferences: Mutex::new(CodecPreferences::default()),
            local_step_codecs: Mutex::new(local_step_codecs),
            #[cfg(feature = "webrtc-codecs")]
            input_encoders,
            message_times: MessageTimes::new(),
            generation: Mutex::new(options.generation),
            adopted_generation: std::sync::atomic::AtomicBool::new(false),
            push_gate: RwLock::new(()),
            streams: Arc::default(),
            state: Mutex::new(State {
                auto_resume_tracks: options.auto_resume_tracks,
                sdp_max_attempts: options.sdp_poll.max_attempts,
                ..State::default()
            }),
            options,
        }
    }

    // ------------------------------------------------------------------
    // Introspection
    // ------------------------------------------------------------------

    pub fn status(&self) -> ReactorStatus {
        self.state.lock().unwrap().status
    }

    pub fn session_id(&self) -> Option<String> {
        self.state.lock().unwrap().session_id.clone()
    }

    /// The id the session's step results and recording are addressed by
    /// (`/sessions/{id}/steps`): the session id, except for a session this
    /// client started on a local runtime, which keeps them under the id the
    /// client minted for it while transport goes through the runtime's fixed
    /// one. Kept once the session ends, as the results are; `None` before any
    /// session.
    pub fn results_session_id(&self) -> Option<String> {
        if self.options.local {
            if let Some(key) = self.coordinator.local_session_key() {
                return Some(key);
            }
        }
        self.session_id()
    }

    pub fn capabilities(&self) -> Option<Capabilities> {
        self.state.lock().unwrap().capabilities.clone()
    }

    /// The session resource from the coordinator, or `None` when disconnected.
    pub fn session_info(&self) -> Option<SessionResponse> {
        self.state.lock().unwrap().session_info.clone()
    }

    pub fn last_error(&self) -> Option<ReactorError> {
        self.state.lock().unwrap().last_error.clone()
    }

    pub fn track_mapping(&self) -> Vec<TrackMappingEntry> {
        self.state.lock().unwrap().track_mapping.clone()
    }

    pub fn subscribe(&self) -> futures::channel::mpsc::UnboundedReceiver<ReactorEvent> {
        self.dispatcher.subscribe()
    }

    /// How many step results the data channel has delivered to an awaiting
    /// [`Reactor::step`] since the client was created. Read in a
    /// [`Reactor::subscribe_tapped`] tap, it tells how many results came
    /// before the event, as the data channel interleaved them with the
    /// model's messages.
    ///
    /// Each result is counted before its step can read it: a step that
    /// reads this once its result came reads a count that includes it, its
    /// place among the results while no other step runs at once.
    pub fn step_results_received(&self) -> u64 {
        self.data.step_results_received()
    }

    /// [`Reactor::subscribe`], with `tap` called with each event on the
    /// thread that dispatches it, before it is queued for the receiver.
    pub fn subscribe_tapped(
        &self,
        tap: crate::events::EventTap,
    ) -> futures::channel::mpsc::UnboundedReceiver<ReactorEvent> {
        self.dispatcher.subscribe_tapped(tap)
    }

    // ------------------------------------------------------------------
    // Connection lifecycle
    // ------------------------------------------------------------------

    pub async fn connect(&self, connect_options: ConnectOptions) -> Result<(), CoreError> {
        {
            let mut state = self.state.lock().unwrap();
            if state.status != ReactorStatus::Disconnected {
                return Err(CoreError::InvalidState(format!(
                    "connect() while status is {}",
                    state.status
                )));
            }
            // Atomically guard + update: both happen in the same lock acquisition
            // so that two concurrent connect() calls cannot both pass the check.
            state.closing = false;
            state.teardown_reason = None;
            state.status = ReactorStatus::Connecting;
            state.heartbeat_epoch = state.heartbeat_epoch.wrapping_add(1);
            state.connect_started_ms = Some(self.platform.now_ms());
            state.time_to_connect_ms = None;
            if let Some(auto_resume) = connect_options.auto_resume_tracks {
                state.auto_resume_tracks = auto_resume;
            }
            if let Some(attempts) = connect_options.max_sdp_attempts {
                state.sdp_max_attempts = attempts;
            }
        }
        *self.generation.lock().unwrap() = self.options.generation;
        let adopts =
            connect_options.adopt_session_generation && connect_options.session_id.is_some();
        self.adopted_generation
            .store(adopts, std::sync::atomic::Ordering::Relaxed);
        // Frames timed before this connection belong to no batch of it. Cleared
        // here, at the boundary, not when the reporter task first runs: the host
        // can push frames before that.
        self.begin_connection();
        self.dispatcher
            .dispatch(ReactorEvent::StatusChanged(ReactorStatus::Connecting));

        match self.connect_inner(connect_options).await {
            Ok(()) => Ok(()),
            Err(error) => {
                self.emit_error(error.details(Some("connect")));
                self.teardown(false, true).await;
                Err(error)
            }
        }
    }

    async fn connect_inner(&self, connect_options: ConnectOptions) -> Result<(), CoreError> {
        let session_id = match &connect_options.session_id {
            Some(id) => {
                let mut state = self.state.lock().unwrap();
                state.session_id = Some(id.clone());
                state.created_session = false;
                id.clone()
            }
            None => {
                let created = self.coordinator.create_session().await?;
                let mut state = self.state.lock().unwrap();
                state.session_id = Some(created.session_id.clone());
                state.created_session = true;
                let session_id = created.session_id.clone();
                state.session_info = Some(created);
                session_id
            }
        };
        self.dispatcher
            .dispatch(ReactorEvent::SessionIdChanged(Some(session_id.clone())));
        self.set_status(ReactorStatus::Waiting);

        // The offer depends on the generation mode, so a connection that
        // adopts the session's mode learns it before building one.
        let adopts = self
            .adopted_generation
            .load(std::sync::atomic::Ordering::Relaxed);
        let preset_tracks = self.options.preset_tracks.clone().filter(|_| !adopts);
        if let Some(preset) = preset_tracks {
            // Parallel path: the caller already knows the model's tracks, so
            // build the SDP offer while the session-ready poll is still in
            // flight instead of waiting for it to report capabilities first.
            let signaling = self.signaling(&session_id);
            let (session_result, prepared_result) =
                futures::future::join(self.coordinator.poll_session_ready(&session_id), async {
                    let ice_servers = signaling.ice_servers().await?;
                    self.prepare_offer(&ice_servers, &preset).await
                })
                .await;
            let session = session_result?;
            check_generation(self.options.generation, &session)?;
            let capabilities = session
                .capabilities
                .clone()
                .ok_or_else(|| CoreError::Decode("ready session missing capabilities".into()))?;

            if !tracks_match(&capabilities.tracks, &preset) {
                // The offer was built from the wrong track list — discard it
                // without ever sending it, rather than negotiating a session
                // the caller didn't ask for.
                if prepared_result.is_ok() {
                    let _ = self.peer.close().await;
                }
                return Err(CoreError::PresetTracksMismatch {
                    expected: preset,
                    actual: capabilities.tracks,
                });
            }
            let prepared = prepared_result?;

            {
                let mut state = self.state.lock().unwrap();
                state.tracks = capabilities.tracks.clone();
                state.capabilities = Some(capabilities.clone());
                state.session_info = Some(session);
            }
            self.dispatcher
                .dispatch(ReactorEvent::CapabilitiesReceived(capabilities));

            self.finish_transport(&session_id, false, connect_options.connection_id, prepared)
                .await?;
        } else {
            let session = self.coordinator.poll_session_ready(&session_id).await?;
            if adopts {
                *self.generation.lock().unwrap() = session_generation(&session)?;
            } else {
                check_generation(self.options.generation, &session)?;
            }
            let capabilities = session
                .capabilities
                .clone()
                .ok_or_else(|| CoreError::Decode("ready session missing capabilities".into()))?;
            {
                let mut state = self.state.lock().unwrap();
                state.tracks = capabilities.tracks.clone();
                state.capabilities = Some(capabilities.clone());
                state.session_info = Some(session);
            }
            self.dispatcher
                .dispatch(ReactorEvent::CapabilitiesReceived(capabilities));

            self.establish_transport(&session_id, false, connect_options.connection_id)
                .await?;
        }

        self.set_status(ReactorStatus::Ready);
        if self.state.lock().unwrap().auto_resume_tracks {
            self.auto_resume_recv_tracks().await;
        }
        Ok(())
    }

    /// Reconnect using the existing session — tearing down the live connection
    /// first if there is one, without terminating the session server-side (the
    /// whole point of calling this instead of `disconnect()` then `connect()`).
    ///
    /// `max_sdp_attempts`, if given, overrides the SDP-answer poll attempt
    /// limit for this reconnect (and sticks for whatever follows, same as
    /// [`ConnectOptions::max_sdp_attempts`]) — otherwise the last `connect()`'s
    /// value carries over unchanged.
    ///
    /// Errors if there is no session to reconnect to at all — nothing has ever
    /// connected, or a previous `disconnect()` already terminated it.
    pub async fn reconnect(&self, max_sdp_attempts: Option<u32>) -> Result<(), CoreError> {
        let currently_ready = self.state.lock().unwrap().status == ReactorStatus::Ready;
        if currently_ready {
            // recoverable=true: keep the session this reconnect is about to reuse.
            // Unlike disconnect(), reconnect() is never the caller asking to end it.
            self.disconnect(true).await?;
        }

        let session_id = {
            let mut state = self.state.lock().unwrap();
            let sid = state
                .session_id
                .clone()
                .ok_or_else(|| CoreError::InvalidState("reconnect() without a session".into()))?;
            if let Some(attempts) = max_sdp_attempts {
                state.sdp_max_attempts = attempts;
            }
            // Reset transport state and bump epoch atomically with the guard check.
            state.closing = false;
            state.teardown_reason = None;
            state.peer_connected = false;
            state.data_open = false;
            state.control_open = false;
            state.ice_buffer.clear();
            state.ice_gathering_complete = false;
            state.ice_final_sent = false;
            state.ice_ready = false;
            state.status = ReactorStatus::Connecting;
            state.heartbeat_epoch = state.heartbeat_epoch.wrapping_add(1);
            state.connect_started_ms = Some(self.platform.now_ms());
            state.time_to_connect_ms = None;
            sid
        };
        // As in connect(): the previous connection's frames end here.
        self.begin_connection();
        self.dispatcher
            .dispatch(ReactorEvent::StatusChanged(ReactorStatus::Connecting));
        self.set_status(ReactorStatus::Waiting);

        match self.establish_transport(&session_id, true, None).await {
            Ok(()) => {
                self.set_status(ReactorStatus::Ready);
                if self.state.lock().unwrap().auto_resume_tracks {
                    self.auto_resume_recv_tracks().await;
                }
                Ok(())
            }
            Err(error) => {
                self.emit_error(error.details(Some("reconnect")));
                self.teardown(true, true).await;
                Err(error)
            }
        }
    }

    /// Tear down the connection. `recoverable` is an internal knob — every public
    /// entry point but `reconnect()` calls this with `false`: a caller-initiated
    /// `disconnect()` terminates the session server-side (when this client created
    /// it; adopted sessions are the creator's to terminate, not this client's), no
    /// exceptions. `reconnect()` is the one caller that wants the session kept.
    pub async fn disconnect(&self, recoverable: bool) -> Result<(), CoreError> {
        self.teardown(recoverable, false).await;
        Ok(())
    }

    async fn establish_transport(
        &self,
        session_id: &str,
        reconnect: bool,
        adopt_connection_id: Option<u32>,
    ) -> Result<(), CoreError> {
        let signaling = self.signaling(session_id);
        let ice_servers = signaling.ice_servers().await?;
        let tracks = self.state.lock().unwrap().tracks.clone();
        let prepared = self.prepare_offer(&ice_servers, &tracks).await?;
        self.finish_transport(session_id, reconnect, adopt_connection_id, prepared)
            .await
    }

    /// Have the peer build its offer for `tracks`, then, in a stepped
    /// session, rewrite it into the one this client sends: see
    /// [`crate::step::stepped_offer`]. The codec preferences and the local
    /// codecs are read once, here, so a [`Reactor::set_codec_preference`]
    /// takes effect on the next offer, the next connection's or reconnect's.
    async fn prepare_offer(
        &self,
        ice_servers: &[IceServer],
        tracks: &[TrackCapability],
    ) -> Result<PreparedOffer, CoreError> {
        let preferences = self.codec_preferences.lock().unwrap().clone();
        let local = self.local_step_codecs.lock().unwrap().clone();
        let tracks = self.media_tracks(tracks, &preferences, &local);
        let mut prepared = self.peer.prepare(ice_servers, &tracks).await?;
        if self.is_stepped() {
            prepared.sdp_offer = stepped_offer(
                &prepared.sdp_offer,
                &prepared.track_mapping,
                &preferences,
                &local,
            );
        }
        Ok(prepared)
    }

    /// The tracks that get an RTP transceiver. All of them when streamed. In
    /// a stepped session an input (sendonly) video track gets one only to
    /// negotiate its step frames' codec: when the offer can declare encoded
    /// step frames, as far as this side decides it (see
    /// [`crate::step::may_encode_step_frames`]), so a session that falls back
    /// to raw frames offers no section for them. Its frames ride the data
    /// channel, so the transceiver stays mute — [`Reactor::push_video_frame`]
    /// buffers for the next step rather than sending media, and pausing never
    /// flips it. An input audio track's frames are always raw, so it gets
    /// none.
    fn media_tracks(
        &self,
        tracks: &[TrackCapability],
        preferences: &CodecPreferences,
        local: &LocalStepCodecs,
    ) -> Vec<TrackCapability> {
        if !self.is_stepped() {
            return tracks.to_vec();
        }
        let encoded_inputs = may_encode_step_frames(tracks, preferences, local);
        tracks
            .iter()
            .filter(|t| {
                t.direction != TrackDirection::Sendonly
                    || (encoded_inputs && t.kind == SessionTrackKind::Video)
            })
            .cloned()
            .collect()
    }

    /// Registers the connection and exchanges the SDP offer/answer for a peer
    /// connection already built by [`Self::establish_transport`]'s sequential
    /// path, or by `connect_inner`'s `preset_tracks` fast path, which builds
    /// it concurrently with the session-ready poll instead of calling this
    /// function's caller.
    async fn finish_transport(
        &self,
        session_id: &str,
        reconnect: bool,
        adopt_connection_id: Option<u32>,
        prepared: PreparedOffer,
    ) -> Result<(), CoreError> {
        let signaling = self.signaling(session_id);

        let gate_receiver = {
            let mut state = self.state.lock().unwrap();
            let (tx, rx) = oneshot::channel();
            state.ready_gate = Some(tx);
            Self::check_ready_locked(&mut state);
            rx
        };

        {
            let mut state = self.state.lock().unwrap();
            state.track_mapping = prepared.track_mapping.clone();
        }

        let existing_connection_id = self.state.lock().unwrap().connection_id;
        let connection_id = match (adopt_connection_id, reconnect, existing_connection_id) {
            (Some(adopted), _, _) => adopted,
            (None, true, Some(existing)) => existing,
            _ => signaling.register_connection().await?,
        };
        let replace_sdp =
            reconnect && adopt_connection_id.is_none() && existing_connection_id.is_some();
        {
            let mut state = self.state.lock().unwrap();
            state.connection_id = Some(connection_id);
            state.ice_ready = true;
        }
        self.flush_ice(&signaling).await;

        signaling
            .send_sdp_offer(
                connection_id,
                &prepared.sdp_offer,
                &prepared.track_mapping,
                replace_sdp,
            )
            .await?;
        let answer = signaling.poll_sdp_answer(connection_id).await?;
        if let Some(reassigned) = answer.connection_id {
            self.state.lock().unwrap().connection_id = Some(reassigned);
        }
        // A concurrent `on_peer_connection_state` teardown (REA-5659) may close
        // the peer transport at any point up to and including while this call is
        // in flight. Check first, to skip a call already known to fail against a
        // transport that's gone; and check again if it does fail, since the same
        // teardown can also land *during* the call — either way, prefer the real
        // recorded reason over whatever generic error (e.g. "not prepared")
        // calling into an already-closing transport produces.
        if let Some(error) = self.teardown_error() {
            return Err(error);
        }
        if let Err(error) = self.peer.set_remote_description(&answer.sdp_answer).await {
            return Err(self.teardown_error().unwrap_or(error));
        }
        if self.is_stepped() {
            let mut state = self.state.lock().unwrap();
            state.step_frame_encodings = negotiated_encodings(
                &answer.sdp_answer,
                &prepared.sdp_offer,
                &prepared.track_mapping,
            );
            state.encoded_step_frames =
                negotiates_encoded_step_frames(&answer.sdp_answer, &prepared.sdp_offer);
        }

        match timeout(
            &self.platform,
            self.options.ready_timeout,
            "transport readiness",
            gate_receiver,
        )
        .await?
        {
            // A step's inputs and result each ride one data-channel message:
            // without chunking a single camera frame outgrows it, so a stepped
            // session fails here rather than at its first step. A client that
            // adopted the session's mode only observes: it sends no step and
            // receives no step result, so it needs no chunking.
            Ok(()) if self.sends_steps() && !self.peer.data_channel_chunked() => {
                Err(CoreError::ChunkingRequired)
            }
            Ok(()) => Ok(()),
            // The gate is dropped when `teardown()` clears `ready_gate` — which
            // happens for this same REA-5659 race (a peer failure landing after
            // `set_remote_description` succeeded but before readiness) as much
            // as for an ordinary disconnect. Prefer the recorded reason.
            Err(_cancelled) => Err(self.teardown_error().unwrap_or(CoreError::Aborted)),
        }
    }

    /// `Some` when a concurrent `on_peer_connection_state` teardown (REA-5659)
    /// has closed the transport — the real reason it recorded, in place of
    /// whatever generic error calling into the now-closed transport produces.
    ///
    /// Gated on `teardown_reason` rather than `closing` alone: `closing` is
    /// also set by an ordinary caller-initiated `disconnect()`, which never
    /// records a reason — that case must fall through to the caller's own
    /// error (e.g. `Aborted`), not get misreported as `Disconnected`.
    fn teardown_error(&self) -> Option<CoreError> {
        let state = self.state.lock().unwrap();
        state
            .teardown_reason
            .map(|reason| CoreError::Disconnected(format!("peer connection state: {reason:?}")))
    }

    async fn teardown(&self, recoverable: bool, already_failing: bool) {
        let (terminate_session, session_id) = {
            let mut state = self.state.lock().unwrap();
            state.closing = true;
            state.ready_gate = None;
            let terminate = !recoverable && state.created_session;
            (terminate, state.session_id.clone())
        };

        self.control.fail_all("disconnected");
        self.data.fail_all("disconnected");

        if let Err(error) = self.peer.close().await {
            log::warn!("peer close failed: {error}");
        }

        // The stats baseline belongs to the peer connection that produced it. The
        // SSRC check in `StatsSampler` would catch the reconnect anyway; dropping
        // it here is what keeps the first sample afterwards from reporting a rate
        // averaged over the gap the disconnect left.
        self.stats.reset();

        if terminate_session {
            if let Some(id) = &session_id {
                if let Err(error) = self.coordinator.terminate_session(id).await {
                    log::warn!("session termination failed: {error}");
                }
            }
        }

        // Each output track's decoder state lived with the data channel that
        // just closed: the next connection's streams start over at their
        // keyframes. Reset outside the state lock, so no decoder is dropped
        // under it.
        self.frame_decoders.reset();

        let session_cleared = {
            let mut state = self.state.lock().unwrap();
            state.peer_connected = false;
            state.data_open = false;
            state.control_open = false;
            state.ice_buffer.clear();
            state.ice_gathering_complete = false;
            state.ice_final_sent = false;
            state.ice_ready = false;
            state.track_mapping.clear();
            state.step_frame_encodings.clear();
            state.encoded_step_frames = false;
            state.paused_tracks.clear();
            if recoverable {
                false
            } else {
                state.session_id = None;
                state.session_info = None;
                state.created_session = false;
                state.connection_id = None;
                state.capabilities = None;
                state.tracks.clear();
                true
            }
        };

        // The input tracks' streams start over at keyframes too, on fresh
        // encoders. Encoded frames still buffered continue the streams of
        // the connection that closed, which decode on none of the next.
        // Outside `state`: an encoder hands its frame on, which takes
        // `state`, while it holds the encoders.
        let reset_inputs = || {
            let cut = self.step_inputs.drop_encoded();
            if !cut.is_empty() {
                log::warn!(
                    "dropping the buffered encoded step input frames of {cut:?}: their connection closed"
                );
            }
            if session_cleared {
                // Frames buffered for a session that is gone.
                self.step_inputs.clear();
            }
            // Whatever was dropped, each track's first frame on the next
            // connection is a keyframe anyway.
            self.step_inputs.clear_keyframe_requests();
        };
        #[cfg(feature = "webrtc-codecs")]
        match &self.input_encoders {
            Some(encoders) => encoders.reset(reset_inputs),
            None => reset_inputs(),
        }
        #[cfg(not(feature = "webrtc-codecs"))]
        reset_inputs();

        self.set_status(ReactorStatus::Disconnected);
        if session_cleared && !already_failing {
            self.dispatcher
                .dispatch(ReactorEvent::SessionIdChanged(None));
        }
    }

    // ------------------------------------------------------------------
    // Peer event intake
    // ------------------------------------------------------------------

    pub async fn handle_peer_event(&self, event: PeerEvent) {
        match event {
            PeerEvent::ConnectionStateChanged(connection_state) => {
                self.on_peer_connection_state(connection_state).await;
            }
            PeerEvent::DataChannelOpen => {
                // Results from here on are this channel's: they start its
                // streams. One of the closed channel's, queued before this
                // event, was refused (see `FrameDecoders::reset`).
                self.frame_decoders.open();
                let mut state = self.state.lock().unwrap();
                state.data_open = true;
                Self::check_ready_locked(&mut state);
            }
            PeerEvent::ControlChannelOpen => {
                let mut state = self.state.lock().unwrap();
                state.control_open = true;
                Self::check_ready_locked(&mut state);
            }
            PeerEvent::DataChannelMessage(raw) => self.on_data_message(&raw),
            PeerEvent::ControlChannelMessage(raw) => self.on_control_message(&raw),
            PeerEvent::TrackReceived { name, mid } => {
                let resolved = name.or_else(|| {
                    let state = self.state.lock().unwrap();
                    mid.as_ref().and_then(|m| {
                        state
                            .track_mapping
                            .iter()
                            .find(|entry| &entry.mid == m)
                            .map(|entry| entry.name.clone())
                    })
                });
                match resolved {
                    Some(name) => {
                        self.dispatcher
                            .dispatch(ReactorEvent::TrackReceived { name, mid });
                    }
                    None => log::warn!("received track with unknown mid {mid:?}"),
                }
            }
            PeerEvent::IceCandidate(candidate) => {
                let ready = {
                    let mut state = self.state.lock().unwrap();
                    state.ice_buffer.push(candidate);
                    state.ice_ready
                };
                if ready {
                    self.notify_ice_flush();
                }
            }
            PeerEvent::IceGatheringComplete => {
                let ready = {
                    let mut state = self.state.lock().unwrap();
                    state.ice_gathering_complete = true;
                    state.ice_ready
                };
                if ready {
                    self.notify_ice_flush();
                }
            }
        }
    }

    async fn on_peer_connection_state(&self, connection_state: PeerConnectionState) {
        match connection_state {
            PeerConnectionState::Connected => {
                let mut state = self.state.lock().unwrap();
                state.peer_connected = true;
                Self::check_ready_locked(&mut state);
            }
            PeerConnectionState::Failed
            | PeerConnectionState::Disconnected
            | PeerConnectionState::Closed => {
                let should_report = {
                    let state = self.state.lock().unwrap();
                    !state.closing && state.status != ReactorStatus::Disconnected
                };
                if should_report {
                    self.emit_error(ErrorDetails::new(
                        codes::DISCONNECTED,
                        format!("peer connection state: {connection_state:?}"),
                        true,
                    ));
                    // Recorded before teardown() sets `closing`, so a negotiation
                    // still in flight (see `finish_transport`) can report the real
                    // reason instead of calling into a transport this is about to
                    // close out from under it.
                    self.state.lock().unwrap().teardown_reason = Some(connection_state);
                    self.teardown(true, true).await;
                }
            }
            PeerConnectionState::New | PeerConnectionState::Connecting => {}
        }
    }

    fn on_data_message(&self, raw: &[u8]) {
        // The start of a reply's `reply_decode` stage, for the awaiting
        // send_command(). Taken here, after the host's event queue: the hop
        // from the engine's thread to this loop is not timed.
        let clock = || self.platform.monotonic_ms();
        // A step result is decoded here, in the order results arrive: an
        // encoded track's stream runs on from one result into the next.
        let decode_step = |tracks| self.frame_decoders.decode_tracks(tracks);
        let handled = self
            .data
            .handle_message_at(raw, Some(&clock), Some(&decode_step));
        self.restart_lost_tracks();
        let Some(handled) = handled else {
            return;
        };
        match handled.payload {
            None => {
                // A bodyless command acknowledgement — already delivered to
                // an awaiting send_command() call as `Ok(None)` if one was
                // pending; there is no message content to publish either way.
            }
            Some(data_server_message::Payload::Message(model_message)) => {
                let value = json!({
                    "type": model_message.r#type,
                    "data": model_message.data.map(struct_to_value).unwrap_or(Value::Null),
                });
                self.dispatcher.dispatch(ReactorEvent::Message(value));
            }
            Some(data_server_message::Payload::Error(error)) => {
                if handled.correlated {
                    // Already delivered to the awaiting send_command() call
                    // as a correlated CoreError::CommandRequest — raising it
                    // globally too would double-report the same failure.
                    return;
                }
                // No pending request matched this reply's request_id (e.g. it
                // arrived after a timeout already cancelled the correlation).
                // There is no awaiting caller left to deliver it to, so this
                // is the only signal callers get that it failed. Its track,
                // when it names one, goes with it: an `input_decode_failed`
                // says which input track's next frame must be a keyframe.
                // The runtime could not decode this track's pushed frames and
                // drops them up to the next keyframe: the frames the core
                // encodes for it start at one.
                if error.code == INPUT_DECODE_FAILED {
                    if let Some(track) = &error.track {
                        self.step_inputs.request_keyframe(track);
                    }
                }
                // A refused stream stays refused: sending it again is refused
                // the same way.
                let recoverable = error.code != codes::STREAM_REFUSED;
                if error.code == codes::STREAM_REFUSED {
                    if let Some(stream_id) = &error.stream_id {
                        self.streams.refuse(stream_id);
                    }
                }
                let mut details = ErrorDetails::new(error.code, error.message, recoverable);
                details.track = error.track;
                details.stream_id = error.stream_id;
                self.emit_error(details);
            }
            Some(data_server_message::Payload::StepResult(result)) if !handled.correlated => {
                // Its step() already gave up (timeout) — nobody to hand it to.
                // Its tracks were decoded all the same, so the streams that
                // run on into the next result keep up.
                log::warn!("dropping uncorrelated result of step {}", result.step);
            }
            Some(data_server_message::Payload::StepResult(_)) => {
                // Delivered to the awaiting step() call.
            }
        }
    }

    /// Handle a decoded control-channel push. [`ControlCorrelator::handle_message`]
    /// already resolved any pending request this correlates to; this only
    /// covers responses/notifications the core additionally surfaces as a
    /// [`ReactorEvent::RuntimeMessage`] for host/app listeners — clip
    /// results (also returned directly from `request_clip`/
    /// `request_recording`) and unprompted pushes like moderation.
    fn on_control_message(&self, raw: &[u8]) {
        let Some(payload) = self.control.handle_message(raw) else {
            return;
        };
        match payload {
            ServerPayload::ClipReady(ready) => {
                let clip = clip_from_ready(ready, self.coordinator.api_url());
                self.dispatch_runtime_message(
                    message_type::CLIP_READY,
                    serde_json::to_value(&clip).unwrap_or(Value::Null),
                );
            }
            ServerPayload::ClipFailed(failed) => {
                self.dispatch_runtime_message(
                    message_type::CLIP_FAILED,
                    json!({ "reason": failed.reason }),
                );
            }
            ServerPayload::Moderation(m) => {
                self.dispatch_runtime_message(
                    message_type::MODERATION,
                    json!({
                        "action": m.action,
                        "input_kind": m.input_kind,
                        "command": m.command,
                        "categories": m.categories,
                        "message": m.message,
                    }),
                );
            }
            ServerPayload::ModelSchema(_)
            | ServerPayload::PublishTrack(_)
            | ServerPayload::SessionEnded(_)
            | ServerPayload::Error(_) => {}
        }
    }

    fn dispatch_runtime_message(&self, kind: &str, data: Value) {
        self.dispatcher.dispatch(ReactorEvent::RuntimeMessage(
            json!({ "type": kind, "data": data }),
        ));
    }

    fn check_ready_locked(state: &mut State) {
        if state.peer_connected && state.data_open && state.control_open {
            if let Some(gate) = state.ready_gate.take() {
                let _ = gate.send(());
            }
        }
    }

    // ------------------------------------------------------------------
    // Messaging
    // ------------------------------------------------------------------

    /// Send an application command and wait for its correlated reply
    /// (`reactor_wire.v1` `MessageKind::Request`/`Response`). `None` means
    /// the handler ran and acknowledged the command but returned no message.
    pub async fn send_command(
        &self,
        command: &str,
        data: Value,
        uploads: Option<BTreeMap<String, FileRef>>,
    ) -> Result<Option<Value>, CoreError> {
        self.send_command_from(command, data, uploads, None).await
    }

    /// [`Reactor::send_command`], for a binding that tells when its call came
    /// in (*entry*), so the command's `ffi_parse` and `spawn` stages are timed
    /// too.
    pub async fn send_command_from(
        &self,
        command: &str,
        data: Value,
        uploads: Option<BTreeMap<String, FileRef>>,
        entry: Option<CommandEntry>,
    ) -> Result<Option<Value>, CoreError> {
        let generation = self.message_times.generation();
        let started_ms = self.platform.monotonic_ms();
        self.ensure_ready()?;
        let payload = build_command_payload(command, data, uploads)?;
        let built_ms = self.platform.monotonic_ms();
        let mut stages = vec![(message_stages::BUILD, built_ms - started_ms)];
        if let Some(entry) = entry {
            stages.push((
                message_stages::FFI_PARSE,
                entry.parsed_ms - entry.entered_ms,
            ));
            stages.push((message_stages::SPAWN, started_ms - entry.parsed_ms));
        }
        let (response, resolved_ms) = self
            .data_request(
                "send_command",
                command,
                payload,
                self.options.control_request_timeout,
                CommandTiming {
                    generation,
                    built_ms,
                    stages,
                },
            )
            .await?;
        let reply = match response {
            None => Ok(None),
            Some(data_server_message::Payload::Message(model_message)) => Ok(Some(json!({
                "type": model_message.r#type,
                "data": model_message.data.map(struct_to_value).unwrap_or(Value::Null),
            }))),
            Some(data_server_message::Payload::Error(e)) => Err(CoreError::CommandRequest {
                command: command.to_string(),
                code: e.code,
                message: e.message,
            }),
            Some(data_server_message::Payload::StepResult(_)) => Err(CoreError::decode(format!(
                "unexpected step reply to command '{command}'"
            ))),
        };
        // A reply the model sent, a message or an error, resolved its request:
        // it counts here as it did in the stages before.
        if let Some(resolved_ms) = resolved_ms {
            self.message_times.add_from(
                generation,
                message_stages::DELIVERY,
                self.platform.monotonic_ms() - resolved_ms,
            );
        }
        reply
    }

    /// The monotonic clock the SDK times its stages on, for a binding that
    /// times a stage of its own (see [`Reactor::send_command_from`]).
    pub fn monotonic_ms(&self) -> f64 {
        self.platform.monotonic_ms()
    }

    /// The connection a command's timing belongs to, to pass back with
    /// [`Reactor::add_message_stage`].
    pub fn message_generation(&self) -> u64 {
        self.message_times.generation()
    }

    /// Add one command's time in a stage a binding timed itself, such as
    /// `ffi_return`. A command of an earlier connection is left out.
    pub fn add_message_stage(&self, generation: u64, stage: &'static str, ms: f64) {
        self.message_times.add_from(generation, stage, ms);
    }

    /// Send *payload* and await its correlated reply, with when the reply
    /// resolved its request, if that was noted. The `encode` stage runs from
    /// *timing*'s `built_ms` until the command is handed to the data channel's
    /// send, and `reply_decode` from the reply's arrival until it resolved the
    /// request. The stages timed before, in *timing*, count once the channel
    /// took the command, with `encode`.
    async fn data_request(
        &self,
        operation: &str,
        label: &str,
        payload: data_client_message::Payload,
        request_timeout: Duration,
        timing: CommandTiming,
    ) -> Result<(Option<data_server_message::Payload>, Option<f64>), CoreError> {
        let CommandTiming {
            generation,
            built_ms,
            stages,
        } = timing;
        let pending = self.data.begin(payload);
        let request = ForgetOnDrop {
            data: &self.data,
            request_id: pending.request_id.clone(),
        };
        // `encode` ends as the command reaches the channel: from there the
        // chunked channel's own `queue_wait` and `send` take over, so the two
        // must not overlap. Counted once the channel took it.
        let handed_ms = self.platform.monotonic_ms();
        self.send_pending(operation, &pending)?;
        for (stage, ms) in stages {
            self.message_times.add_from(generation, stage, ms);
        }
        self.message_times
            .add_from(generation, message_stages::ENCODE, handed_ms - built_ms);
        let outcome = self
            .await_data_response(label, pending, request_timeout)
            .await;
        let arrival = self.data.take_arrival(&request.request_id);
        if let (Some(arrival), Ok(_)) = (arrival, &outcome) {
            self.message_times.add_from(
                generation,
                message_stages::REPLY_DECODE,
                arrival.resolved_ms - arrival.arrived_ms,
            );
        }
        outcome.map(|response| (response, arrival.map(|a| a.resolved_ms)))
    }

    /// Check a registered data request against the channel's limit and send
    /// it. On failure nothing was sent and the correlation is cancelled.
    fn send_pending(&self, operation: &str, pending: &PendingData) -> Result<(), CoreError> {
        let max_bytes = self.peer.max_message_bytes();
        if pending.payload.len() > max_bytes {
            self.data.cancel(&pending.request_id);
            return Err(CoreError::MessageTooLarge {
                size: pending.payload.len(),
                max: max_bytes,
            });
        }
        if let Err(error) = self.peer.send_data(&pending.payload, true) {
            self.data.cancel(&pending.request_id);
            // A message the channel refuses as too large (the peer's limit, which
            // only the channel knows) is the caller's to handle, as when the
            // check above refuses it: returned, with no error event.
            if !matches!(error, CoreError::MessageTooLarge { .. }) {
                self.emit_error(error.details(Some(operation)));
            }
            return Err(error);
        }
        Ok(())
    }

    async fn await_data_response(
        &self,
        label: &str,
        pending: PendingData,
        request_timeout: Duration,
    ) -> Result<Option<data_server_message::Payload>, CoreError> {
        match timeout(&self.platform, request_timeout, label, pending.receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_cancelled)) => Err(CoreError::Aborted),
            Err(timeout_error) => {
                self.data.cancel(&pending.request_id);
                Err(timeout_error)
            }
        }
    }

    // ------------------------------------------------------------------
    // Stepped generation
    // ------------------------------------------------------------------

    /// Set the codecs a stepped session prefers for its step frames, most
    /// preferred first: for every track with `track: None`, or for one track,
    /// in place of the session-wide order. `codecs: None` goes back to the
    /// default ([`StepCodec::DEFAULT_ORDER`] for the session, the session's
    /// order for a track). An empty session-wide list turns encoded step
    /// frames off, and every track carries raw frames.
    ///
    /// Callable before `connect()` or during the session. It takes effect on
    /// the next offer, the next connection's or reconnect's: the live
    /// connection keeps what it negotiated. Each track's list is filtered by
    /// what this side can encode (an input track) or decode (an output one),
    /// as [`Reactor::set_local_step_codecs`] and the engine's offer say. An
    /// empty list for one track is taken as `None`: a track cannot turn
    /// encoding off alone.
    pub fn set_codec_preference(&self, track: Option<&str>, codecs: Option<Vec<StepCodec>>) {
        let mut preferences = self.codec_preferences.lock().unwrap();
        match track {
            None => preferences.set_session(codecs),
            Some(track) => preferences.set_track(track, codecs),
        }
    }

    /// Set the codecs this side can carry step frames in: `encode` for the
    /// frames it pushes on input tracks, `decode` for the frames step results
    /// bring on output tracks. The host sets them from the codecs it has;
    /// they filter [`Reactor::set_codec_preference`]'s lists, and until they
    /// are set every track stays raw. Read on the next offer, like the
    /// preferences.
    pub fn set_local_step_codecs(&self, codecs: LocalStepCodecs) {
        *self.local_step_codecs.lock().unwrap() = codecs;
    }

    /// The encoding `track`'s step frames take on this connection, in either
    /// direction, as its SDP answer negotiated it: the codec of an encoded
    /// video track, or [`FrameEncoding::Raw`] for an audio track, a track the
    /// answer gave no step codec, a runtime that does not encode step frames,
    /// and outside a connected stepped session.
    pub fn step_frame_encoding(&self, track: &str) -> FrameEncoding {
        self.state
            .lock()
            .unwrap()
            .step_frame_encodings
            .get(track)
            .copied()
            .unwrap_or(FrameEncoding::Raw)
    }

    /// The encoding of every track the connection mapped, by track name. See
    /// [`Reactor::step_frame_encoding`].
    pub fn step_frame_encodings(&self) -> HashMap<String, FrameEncoding> {
        self.state.lock().unwrap().step_frame_encodings.clone()
    }

    /// Run one step of a stepped session and return what it produced.
    ///
    /// Input frames pushed before the step reach the runtime before it. Once
    /// the session is ready, a runtime that takes them
    /// ([`crate::step::PUSH_FRAMES_RUNTIME_VERSION`] or later, by the version
    /// its session reports) gets each pushed frame at once, in a `PushFrames`
    /// on the same ordered data channel as the commands and steps, and the
    /// runtime never refuses one. Frames pushed before the session is ready,
    /// or to an older runtime, are buffered instead and ride the next step.
    ///
    /// Sends one `RequestStep` on the data channel: `state` (a JSON object of
    /// the model's state fields, or `null`), then `commands` in order, then
    /// every input frame still buffered, per track in push order.
    /// The runtime applies these as separate calls, in that order, then runs
    /// the step; a refusal, part-way or by the model, undoes none of the calls
    /// already applied. Every part may be empty. It answers with the step's
    /// result alone: the frames per output track, the time the step took,
    /// references to any extra files the model kept with it
    /// ([`StepOutput::files`]; their bytes are fetched over HTTP from the
    /// session's step results), what the model returned besides its media
    /// ([`StepOutput::data`]; `None` when it returned none), and — when the
    /// step ran but the model reported a failure — why
    /// ([`StepOutput::error`]; the call still resolves). No event is
    /// published for a step.
    ///
    /// Fails, with nothing sent and the input frames kept for the next step,
    /// when the session is not a ready stepped session or when `state` or a
    /// command's data is not an object. Past that point the buffered frames
    /// belong to this step: if the request cannot be sent, for example because
    /// it exceeds the data channel's `max_message_bytes()`
    /// ([`CoreError::MessageTooLarge`]), the step fails and its frames are
    /// dropped. The buffer itself never holds more than one message's worth of
    /// frames: pushing past that drops the oldest. When that cut into a
    /// track's encoded frames and left some of them, which then no longer
    /// start at their keyframe, the step is refused ([`CoreError::StepRefused`])
    /// with nothing sent and its frames dropped. Once sent, the frames belong
    /// to that step whatever its outcome. The runtime answers every step with a
    /// `StepResult` whose `failure_code` names the outcome: a refusal is
    /// [`CoreError::StepRefused`], a session not ready to step
    /// [`CoreError::StepNotReady`], an oversized result
    /// [`CoreError::StepResultTooLarge`], a state key or command whose handler
    /// failed [`CoreError::StepCommandFailed`] (the step did not run; the calls
    /// before it stay applied), and a session that ended before the result was
    /// sent [`CoreError::StepSessionEnded`], each with the runtime's reason as
    /// its message; any other failure (the connection dropping mid-step) is
    /// [`CoreError::StepFailed`].
    ///
    /// A `DISCONNECTED` or `REQUEST_TIMEOUT` after the request went out leaves
    /// the outcome unknown, as `step_session_ended` does: the runtime may have
    /// applied the state and commands and run the step. Both codes are
    /// recoverable for the connection, not for the step: retrying it can apply
    /// them twice.
    ///
    /// Results are decoded in the order they arrive, each encoded output
    /// track by a decoder it keeps for the connection. When one of those
    /// decoders lost its stream, the core pauses and resumes that track, and
    /// the runtime starts its next frames at a keyframe; the track's frames
    /// fail until then.
    ///
    /// The step is not checked against the model's command schema here: the
    /// core holds no schema to check it against (the runtime validates it,
    /// and refuses it as `step_refused`).
    pub async fn step(
        &self,
        state: Value,
        commands: Vec<StepCommand>,
    ) -> Result<StepOutput, CoreError> {
        let request = self.begin_step(state, commands)?;
        self.send_step(request).await
    }

    /// The synchronous half of [`Reactor::step`]: every check that refuses the
    /// step with nothing sent, then the input frames buffered so far, taken as
    /// of this call, and the request written to the data channel. A binding
    /// that runs the step on another thread calls this on the caller's first,
    /// so a frame pushed once it returns goes to the next step instead of
    /// racing into this one: a push waits while the frames are taken and the
    /// step written, so a `PushFrames` cannot go out ahead of a step that
    /// already began. A failed write is returned by [`Reactor::send_step`],
    /// as the step's outcome.
    pub fn begin_step(
        &self,
        state: Value,
        commands: Vec<StepCommand>,
    ) -> Result<StepRequest, CoreError> {
        let mut request = self.build_step(state, commands)?;
        // The encoders first, then the push lock: the order a frame being
        // encoded takes them in, as it hands itself on. An error raised while
        // they are held is dispatched once both are released.
        self.deferring_events(|| {
            self.holding_input_encoders(|| {
                let _serialized = self.push_lock.lock().unwrap();
                request.media_input = self.step_inputs.take()?;
                // The frames belong to this attempt: a send that fails takes them
                // with it, and their encoded tracks start again at keyframes. What
                // the channel accepts, it delivers; the SDK resends nothing.
                let encoded_tracks = StepInputs::encoded_tracks(&request.media_input);
                let pending = self
                    .data
                    .begin(data_client_message::Payload::RequestStep(request));
                let sent = self.send_pending("step", &pending);
                if sent.is_err() {
                    self.step_inputs.request_keyframes(&encoded_tracks);
                }
                Ok(StepRequest(sent.map(|()| pending)))
            })
        })
    }

    /// Every check [`Reactor::begin_step`] makes, with nothing taken: `Ok`
    /// when it would accept this state and these commands now. A binding that
    /// pushes a step's own frames just before the step asks this first, so a
    /// step refused for its state or commands, or for the session, leaves the
    /// buffer as the caller left it.
    pub fn check_step(&self, state: &Value, commands: &[StepCommand]) -> Result<(), CoreError> {
        self.build_step(state.clone(), commands.to_vec()).map(drop)
    }

    /// The request [`Reactor::begin_step`] sends, before it takes the frames:
    /// refused here for the session or for the state and commands.
    fn build_step(
        &self,
        state: Value,
        commands: Vec<StepCommand>,
    ) -> Result<RequestStep, CoreError> {
        if !self.is_stepped() {
            return Err(CoreError::InvalidState(
                "step() needs a session connected with generation: stepped".into(),
            ));
        }
        self.ensure_ready()?;
        build_request_step(state, commands, Vec::new())
    }

    /// The rest of [`Reactor::step`], for a request [`Reactor::begin_step`]
    /// returned.
    pub async fn send_step(&self, request: StepRequest) -> Result<StepOutput, CoreError> {
        let pending = request.0?;
        // The result's tracks are decoded as it arrives and kept for this
        // call; dropped with it if it goes away first.
        let request = ForgetOnDrop {
            data: &self.data,
            request_id: pending.request_id.clone(),
        };

        let response = match self
            .await_data_response("step", pending, self.options.step_timeout)
            .await
        {
            Ok(response) => response,
            // Rejected from outside the reply path: the connection dropped
            // with the step in flight (`fail_all`).
            Err(CoreError::CommandRequest { code, message, .. }) => {
                return Err(CoreError::StepFailed { code, message })
            }
            Err(error) => return Err(error),
        };
        match response {
            Some(data_server_message::Payload::StepResult(result)) => {
                match self.data.take_step_tracks(&request.request_id) {
                    Some(tracks) => step_output(result, tracks),
                    // Not decoded on arrival: its tracks are still in it.
                    None => {
                        let output = self.frame_decoders.decode_result(result);
                        self.restart_lost_tracks();
                        output
                    }
                }
            }
            // Every outcome of a step, refusals included, is a StepResult; an
            // Error is not a step reply. Should one arrive anyway, its code
            // passes through untouched.
            Some(data_server_message::Payload::Error(e)) => Err(CoreError::StepFailed {
                code: e.code,
                message: e.message,
            }),
            Some(other) => Err(CoreError::decode(format!(
                "unexpected reply to a step: {other:?}"
            ))),
            None => Err(CoreError::decode("empty reply to a step")),
        }
    }

    /// Whether `track`'s next pushed frames must start at a keyframe, because
    /// the runtime could not decode its frames (`input_decode_failed`) and
    /// drops them until one. Asking clears the mark: the caller about to
    /// encode the track's next frame starts it at a keyframe.
    pub fn take_input_keyframe_request(&self, track: &str) -> bool {
        self.step_inputs.take_keyframe_request(track)
    }

    /// Drop every input frame buffered for the next step. Frames already sent
    /// to the runtime are not recalled.
    pub fn clear_step_inputs(&self) {
        self.holding_input_encoders(|| self.step_inputs.clear());
    }

    /// Run `f` with no pushed frame encoding meanwhile: frames it drops and
    /// the keyframes it asks for are one step, so no frame is encoded in
    /// between on the references just dropped. Never call it holding
    /// `state`, nor from a frame being encoded.
    fn holding_input_encoders<R>(&self, f: impl FnOnce() -> R) -> R {
        #[cfg(feature = "webrtc-codecs")]
        if let Some(encoders) = &self.input_encoders {
            return encoders.hold(f);
        }
        f()
    }

    /// Run `f`, which takes the step input locks (the input encoders and
    /// the push lock), with the error events it raises held back and
    /// dispatched once it returned and released them, in the order raised.
    ///
    /// An event tap runs on the dispatching thread, and may call back into
    /// this reactor, [`Reactor::begin_step`] or a push among others, which
    /// take those same locks: dispatched while they are held, it would
    /// deadlock. Nested calls on the same thread dispatch at the outermost.
    /// A panic in `f` drops what it raised, as the call it came from failed.
    fn deferring_events<R>(&self, f: impl FnOnce() -> R) -> R {
        let key = self as *const Self as usize;
        let outermost = DEFERRED_EVENTS.with(|deferred| {
            let mut deferred = deferred.borrow_mut();
            let nested = deferred.iter().any(|(k, _)| *k == key);
            if !nested {
                deferred.push((key, Vec::new()));
            }
            !nested
        });
        if !outermost {
            return f();
        }
        // Leaves this reactor's queue behind however `f` ends.
        struct Forget(usize);
        impl Drop for Forget {
            fn drop(&mut self) {
                DEFERRED_EVENTS.with(|deferred| {
                    deferred.borrow_mut().retain(|(k, _)| *k != self.0);
                });
            }
        }
        let forget = Forget(key);
        let result = f();
        let events = DEFERRED_EVENTS.with(|deferred| {
            let mut deferred = deferred.borrow_mut();
            deferred
                .iter_mut()
                .find(|(k, _)| *k == key)
                .map(|(_, events)| std::mem::take(events))
                .unwrap_or_default()
        });
        drop(forget);
        for event in events {
            self.dispatcher.dispatch(event);
        }
        result
    }

    pub fn ping(&self) -> Result<(), CoreError> {
        self.peer
            .send_control(&ControlCorrelator::notification(ClientPayload::Ping(
                Ping {},
            )))
    }

    /// Report a batch of client-observed WebRTC quality readings.
    ///
    /// Fire-and-forget, like [`Reactor::ping`]: the runtime is the only
    /// consumer and attaches this connection's own identity to the batch, so
    /// nothing here needs a reply to correlate. `track_stats` holds one
    /// reading per track; `connection_stat` holds the connection-wide
    /// readings (bandwidth estimates, round-trip time) and is normally set on
    /// every batch. One-time facts such as time-to-connect ride only the
    /// first batch after connecting.
    pub fn client_stats(
        &self,
        track_stats: Vec<ClientTrackStat>,
        connection_stat: Option<ClientConnectionStat>,
    ) -> Result<(), CoreError> {
        self.peer.send_control(&ControlCorrelator::notification(
            ClientPayload::ClientStats(ClientStats {
                track_stats,
                connection_stat,
            }),
        ))
    }

    /// Request the model's command schema, delivered as an OpenAPI document.
    pub async fn request_schema(&self) -> Result<Value, CoreError> {
        self.ensure_ready()?;
        self.control_request(
            "request_schema",
            ClientPayload::RequestSchema(RequestSchema {}),
            self.options.control_request_timeout,
        )
        .await
        .and_then(|payload| match payload {
            ServerPayload::ModelSchema(schema) => {
                Ok(schema.openapi.map(struct_to_value).unwrap_or(Value::Null))
            }
            ServerPayload::Error(e) => Err(CoreError::ControlRequest {
                method: "request_schema".to_string(),
                code: e.code,
                message: e.message,
            }),
            _ => Err(CoreError::decode(
                "unexpected control response for request_schema",
            )),
        })
    }

    // ------------------------------------------------------------------
    // Track control
    // ------------------------------------------------------------------

    pub async fn publish_track(&self, name: &str) -> Result<(), CoreError> {
        self.ensure_ready()?;
        let payload = ClientPayload::PublishTrack(PublishTrack {
            name: name.to_string(),
        });
        self.control_request(
            "publish_track",
            payload,
            self.options.control_request_timeout,
        )
        .await
        .and_then(|payload| match payload {
            ServerPayload::PublishTrack(_) => Ok(()),
            ServerPayload::Error(e) => Err(CoreError::ControlRequest {
                method: "publish_track".to_string(),
                code: e.code,
                message: e.message,
            }),
            _ => Err(CoreError::decode(
                "unexpected control response for publish_track",
            )),
        })
        .inspect_err(|error| {
            self.emit_error(error.details(Some("publish_track")));
        })
    }

    pub fn unpublish_track(&self, name: &str) -> Result<(), CoreError> {
        self.ensure_ready()?;
        let payload =
            ControlCorrelator::notification(ClientPayload::UnpublishTrack(UnpublishTrack {
                name: name.to_string(),
            }));
        self.peer.send_control(&payload)
    }

    /// What this client runs on, for its stats readings: the SDK and version
    /// the binding declared, and the system its platform reads.
    pub fn client_environment(&self) -> ClientEnvironment {
        let client = self.coordinator.client_info();
        let platform = self.platform.info();
        // Each value bounded, so no one of them gets a reading refused.
        let bounded = |value: &str| crate::stats::bounded_name(value);
        ClientEnvironment {
            sdk_type: bounded(&client.sdk_type),
            sdk_version: bounded(&client.sdk_version),
            os: bounded(&platform.os),
            os_version: bounded(&platform.os_version),
            arch: bounded(&platform.arch),
            device_model: bounded(&platform.device_model),
        }
    }

    /// Share the [`StageTimes`] the host adds the stages it times to: a
    /// decoded frame reaches the app outside the core.
    pub fn with_stage_times(mut self, stage_times: Arc<StageTimes>) -> Self {
        self.stage_times = stage_times;
        self
    }

    /// Start timing one frame's hand-off to the engine: the time on the
    /// platform's monotonic clock, and the connection it belongs to.
    fn submit_started(&self) -> (f64, u64) {
        (self.platform.monotonic_ms(), self.stage_times.generation())
    }

    /// Time one frame's hand-off to the engine, from [`Self::submit_started`].
    /// A push that a reconnect overtook belongs to the old connection, so it
    /// is left out of the new one's stats.
    fn submitted(&self, track_name: &str, (started_ms, generation): (f64, u64)) {
        self.stage_times.add_from(
            generation,
            track_name,
            SUBMIT,
            self.platform.monotonic_ms() - started_ms,
        );
    }

    /// Push a BGRA frame (`width * height * 4` bytes) into a sendonly video
    /// track.
    ///
    /// Streamed: sent on the track's RTP sender. Stepped: converted to a RAW
    /// RGB frame and sent to the runtime at once, ahead of any later step
    /// (see [`Reactor::step`] for when it is buffered for the next step
    /// instead); a frame whose size does not match its dimensions is dropped
    /// with a warning.
    pub fn push_video_frame(&self, track_name: &str, data: &[u8], width: u32, height: u32) {
        if self.is_stepped() {
            self.buffer_video_frame(
                track_name,
                data,
                width,
                height,
                PixelLayout::Bgra,
                None,
                None,
            );
            return;
        }
        let started = self.submit_started();
        self.peer.push_video_frame(track_name, data, width, height);
        self.submitted(track_name, started);
    }

    /// Push a frame tagged with `user_data`, which reaches the far end as the
    /// frame's metadata when both peers negotiated support for it. Stepped:
    /// sent as for [`Reactor::push_video_frame`], with `user_data` as the
    /// frame's metadata.
    pub fn push_video_frame_with_metadata(
        &self,
        track_name: &str,
        data: &[u8],
        width: u32,
        height: u32,
        user_data: &[u8],
    ) {
        if self.is_stepped() {
            self.buffer_video_frame(
                track_name,
                data,
                width,
                height,
                PixelLayout::Bgra,
                Some(user_data),
                None,
            );
            return;
        }
        let started = self.submit_started();
        self.peer
            .push_video_frame_with_metadata(track_name, data, width, height, user_data);
        self.submitted(track_name, started);
    }

    /// Push a tagged frame stamped with `capture_time_us` (microseconds), the
    /// timestamp the far end reads as the frame's own rather than the one the
    /// transport would assign on push. Pass the same value for every track of one
    /// capture and they arrive as one moment; `user_data` may be empty.
    /// Stepped: sent with the metadata and the capture time.
    pub fn push_video_frame_with_metadata_at(
        &self,
        track_name: &str,
        data: &[u8],
        width: u32,
        height: u32,
        user_data: &[u8],
        capture_time_us: i64,
    ) {
        if self.is_stepped() {
            self.buffer_video_frame(
                track_name,
                data,
                width,
                height,
                PixelLayout::Bgra,
                Some(user_data),
                Some(capture_time_us),
            );
            return;
        }
        let started = self.submit_started();
        self.peer.push_video_frame_with_metadata_at(
            track_name,
            data,
            width,
            height,
            user_data,
            capture_time_us,
        );
        self.submitted(track_name, started);
    }

    /// Starts the timing of a new connection, once every frame push bound to
    /// the connection before ([`Reactor::push_video_frame_of`],
    /// [`Reactor::push_video_frame_timed`]) is through.
    ///
    /// The wait has no bound: a push whose handoff never returns holds the
    /// new connection here, and the wait is synchronous, so cancelling the
    /// connecting future does not interrupt it.
    fn begin_connection(&self) {
        let _gate = self.push_gate.write().unwrap();
        self.stage_times.begin_connection();
        self.message_times.begin_connection();
    }

    /// [`Reactor::push_video_frame_with_metadata_at`], for a frame of the
    /// connection `connection` ([`Reactor::push_begin`]) only: once a newer
    /// connection began, the frame is refused rather than sent into it.
    /// Returns whether the frame was handed on.
    ///
    /// The check and the handoff to the transport happen together: a new
    /// connection waits for a push already past the check to return, so a
    /// frame of one session never reaches the next.
    #[allow(clippy::too_many_arguments)]
    pub fn push_video_frame_of(
        &self,
        connection: u64,
        track_name: &str,
        data: &[u8],
        width: u32,
        height: u32,
        user_data: &[u8],
        capture_time_us: i64,
    ) -> bool {
        let Some(_gate) = self.pushing_on(connection) else {
            return false;
        };
        self.push_video_frame_with_metadata_at(
            track_name,
            data,
            width,
            height,
            user_data,
            capture_time_us,
        );
        true
    }

    /// The connection a frame push belongs to, for a host binding to read as
    /// the app hands it a frame and pass to [`Self::push_video_frame_timed`]:
    /// a reconnect during the binding's own work must not move the frame to
    /// the new connection.
    pub fn push_begin(&self) -> u64 {
        self.stage_times.generation()
    }

    /// The push gate, held to read, when `connection` ([`Self::push_begin`])
    /// is still the current one; `None` once a newer connection began. Hold
    /// it for the whole handoff: a new connection waits for it.
    fn pushing_on(&self, connection: u64) -> Option<std::sync::RwLockReadGuard<'_, ()>> {
        let gate = self.push_gate.read().unwrap();
        (self.push_begin() == connection).then_some(gate)
    }

    /// Push a frame the host binding has already spent *binding_ms*
    /// milliseconds on, since the app handed it over: the binding's own copy
    /// or conversion counts toward `submit` too. *generation* is what
    /// [`Self::push_begin`] returned then; a frame whose connection has since
    /// been replaced is dropped, stepped or streamed, rather than sent into
    /// the new connection, as [`Self::push_video_frame_of`] does. Tagged with
    /// `user_data` when
    /// not empty, and stamped with `capture_time_us` when given, as the other
    /// push methods do.
    #[allow(clippy::too_many_arguments)]
    pub fn push_video_frame_timed(
        &self,
        track_name: &str,
        data: &[u8],
        width: u32,
        height: u32,
        user_data: &[u8],
        capture_time_us: Option<i64>,
        binding_ms: f64,
        generation: u64,
    ) {
        let Some(_gate) = self.pushing_on(generation) else {
            return;
        };
        if self.is_stepped() {
            let metadata = (!user_data.is_empty()).then_some(user_data);
            self.buffer_video_frame(
                track_name,
                data,
                width,
                height,
                PixelLayout::Bgra,
                metadata,
                capture_time_us,
            );
            return;
        }
        let now_ms = self.platform.monotonic_ms();
        let binding_ms = if binding_ms.is_finite() {
            binding_ms.max(0.0)
        } else {
            0.0
        };
        match capture_time_us {
            Some(at) => self
                .peer
                .push_video_frame_with_metadata_at(track_name, data, width, height, user_data, at),
            None if !user_data.is_empty() => self
                .peer
                .push_video_frame_with_metadata(track_name, data, width, height, user_data),
            None => self.peer.push_video_frame(track_name, data, width, height),
        }
        self.submitted(track_name, (now_ms - binding_ms, generation));
    }

    /// Push interleaved PCM with its capture format, before transport resampling.
    ///
    /// Stepped: sent as for [`Reactor::push_video_frame`], as a RAW planar
    /// `(channels, samples)` `int16` frame. The wire frame carries no sample rate, so the
    /// samples must already be at the rate the model's track declares.
    pub fn push_audio_frame(
        &self,
        track_name: &str,
        data: &[i16],
        sample_rate: u32,
        num_channels: u32,
    ) {
        if self.is_stepped() {
            if !self.takes_step_input(track_name, SessionTrackKind::Audio) {
                return;
            }
            match raw_audio_frame(data, num_channels) {
                Some(frame) => self.deferring_events(|| {
                    self.push_step_input(track_name, WireTrackKind::Audio, frame)
                }),
                None => log::warn!(
                    "dropping audio frame for '{track_name}': {} samples do not divide into {num_channels} channels",
                    data.len()
                ),
            }
            return;
        }
        self.peer
            .push_audio_frame(track_name, data, sample_rate, num_channels);
    }

    /// Whether the current connection runs in [`GenerationMode::Stepped`]:
    /// as [`ReactorOptions::generation`] asked, or as the adopted session
    /// reported.
    fn is_stepped(&self) -> bool {
        *self.generation.lock().unwrap() == GenerationMode::Stepped
    }

    /// Whether the current connection is a stepped one this client steps:
    /// stepped, and not adopted from a session another client steps.
    fn sends_steps(&self) -> bool {
        self.is_stepped()
            && !self
                .adopted_generation
                .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether a pushed input frame goes to the runtime now, in a
    /// `PushFrames`: the session is ready, the connection negotiated encoded
    /// step frames (the wire's condition for `PushFrames`), and its runtime,
    /// by the version the session reported, takes them. Otherwise it waits
    /// for the next step.
    fn sends_pushed_frames(&self) -> bool {
        if self.status() != ReactorStatus::Ready {
            return false;
        }
        let state = self.state.lock().unwrap();
        state.encoded_step_frames
            && state
                .session_info
                .as_ref()
                .and_then(|info| info.server_info.as_ref())
                .is_some_and(|server| runtime_takes_pushed_frames(&server.server_version))
    }

    /// Stepped: hand `frame` to the runtime. Sent at once in a `PushFrames`
    /// on the data channel, behind the commands and steps sent before it,
    /// when [`Self::sends_pushed_frames`]; buffered for the next step's
    /// `media_input` otherwise. Frames still buffered from before go first,
    /// so a track's frames keep the order they were pushed in: one push at a
    /// time, so another thread's push cannot go out between them.
    ///
    /// Buffered frames the buffer cannot hand over (an encoded track whose
    /// keyframe its limit evicted) are dropped and raised as an error event,
    /// as a refused step would have reported them.
    fn push_step_input(&self, track_name: &str, kind: WireTrackKind, frame: Frame) {
        let _serialized = self.push_lock.lock().unwrap();
        if !self.sends_pushed_frames() {
            self.step_inputs
                .push(track_name, kind, frame, self.peer.max_message_bytes());
            return;
        }
        if !self.step_inputs.is_empty() {
            match self.step_inputs.take() {
                Ok(buffered) => self.send_pushed_frames(buffered),
                Err(error) => {
                    log::warn!("dropping buffered step input frames: {error}");
                    self.emit_error(error.details(Some("push_frames")));
                }
            }
        }
        self.send_pushed_frames(vec![pushed_frame(track_name, kind, frame)]);
    }

    /// Send `tracks` in one `PushFrames`. Fire-and-forget: the runtime never
    /// refuses one, and no caller waits for it, so frames the channel does not
    /// take (over its message limit, or a channel that failed) are dropped and
    /// raised as an error event.
    fn send_pushed_frames(&self, tracks: Vec<TrackFrames>) {
        let frames: usize = tracks.iter().map(|t| t.frames.len()).sum();
        let encoded = StepInputs::encoded_tracks(&tracks);
        let payload = prost::Message::encode_to_vec(&push_frames_message(tracks));
        let max_bytes = self.peer.max_message_bytes();
        let sent = if payload.len() > max_bytes {
            Err(CoreError::MessageTooLarge {
                size: payload.len(),
                max: max_bytes,
            })
        } else {
            self.peer.send_data(&payload, true)
        };
        if let Err(error) = sent {
            log::warn!("dropping {frames} pushed step input frames: {error}");
            // Frames encoded and not sent leave a gap in their tracks' streams.
            self.step_inputs.request_keyframes(&encoded);
            self.emit_error(error.details(Some("push_frames")));
        }
    }

    /// Open a stream on the input track `track`: a run of frames to it, with
    /// a start and an end, sent on the data channel as fast as the caller has
    /// them. See [`InputStream`]. Experimental: may change in a minor release.
    ///
    /// Sends nothing: the stream starts with its first write. Needs no
    /// [`Self::publish_track`], since the runtime gives a stream's client
    /// the track. Fails at once with `INVALID_STATE` when the session is not
    /// ready, `track` is not one of its input tracks, or the runtime does not
    /// take streams on it: its session descriptor does not mark the track
    /// `"streams": true`, which needs reactor-runtime 3.13.0 or later.
    pub fn open_stream(self: &Arc<Self>, track: &str) -> Result<InputStream, CoreError> {
        if self.status() != ReactorStatus::Ready {
            return Err(CoreError::InvalidState(format!(
                "open_stream('{track}') needs a connected session"
            )));
        }
        let kind = {
            let state = self.state.lock().unwrap();
            let tracks = state
                .capabilities
                .as_ref()
                .map(|c| c.tracks.as_slice())
                .unwrap_or_default();
            let inputs = || {
                tracks
                    .iter()
                    .filter(|t| t.direction == TrackDirection::Sendonly)
                    .map(|t| t.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            match tracks.iter().find(|t| t.name == track) {
                None => {
                    return Err(CoreError::InvalidState(format!(
                        "the session has no track '{track}'; its input tracks are: [{}]",
                        inputs()
                    )))
                }
                Some(t) if t.direction != TrackDirection::Sendonly => {
                    return Err(CoreError::InvalidState(format!(
                        "'{track}' is an output track; a stream feeds an input track: [{}]",
                        inputs()
                    )))
                }
                Some(t) if !t.streams => {
                    return Err(CoreError::InvalidState(format!(
                        "the runtime takes no streams on '{track}'; streams need \
                         reactor-runtime 3.13.0 or later"
                    )))
                }
                Some(t) => t.kind,
            }
        };
        Ok(InputStream::open(
            self,
            &self.streams,
            track,
            kind,
            self.push_begin(),
        ))
    }

    /// Send a stream's `PushFrames` `payloads`, in order, on `connection`:
    /// behind the steps, commands and pushes sent before them, and before
    /// any sent after, as [`Self::push_step_input`] keeps a push. Held for
    /// the whole send, the push gate keeps a new connection from beginning
    /// in between.
    pub(crate) fn send_stream(&self, connection: u64, payloads: &[Vec<u8>]) -> StreamSend {
        let Some(_gate) = self.pushing_on(connection) else {
            return StreamSend::ConnectionGone;
        };
        if self.status() != ReactorStatus::Ready {
            return StreamSend::Failed {
                sent: 0,
                error: CoreError::Disconnected("the session is not connected".into()),
            };
        }
        let _serialized = self.push_lock.lock().unwrap();
        for (sent, payload) in payloads.iter().enumerate() {
            if let Err(error) = self.peer.send_data(payload, true) {
                return StreamSend::Failed { sent, error };
            }
        }
        StreamSend::Sent
    }

    /// The largest data-channel message the connection carries.
    pub(crate) fn max_message_bytes(&self) -> usize {
        self.peer.max_message_bytes()
    }

    /// Whether `track_name` is an input track of a stepped session, whose
    /// transceiver, when [`Self::media_tracks`] gives it one, stays mute.
    fn is_step_input(&self, track_name: &str) -> bool {
        self.is_stepped()
            && self
                .state
                .lock()
                .unwrap()
                .capabilities
                .as_ref()
                .is_some_and(|c| {
                    c.tracks
                        .iter()
                        .any(|t| t.name == track_name && t.direction == TrackDirection::Sendonly)
                })
    }

    /// Whether the session takes `track_name` as an input track of `kind`.
    /// Before the session's tracks are known every push is taken, and the
    /// runtime decides. A frame for any other track is dropped with a warning
    /// here: sent, it would get the whole step refused. A paused track takes
    /// nothing until resumed.
    fn takes_step_input(&self, track_name: &str, kind: SessionTrackKind) -> bool {
        let state = self.state.lock().unwrap();
        if state.paused_tracks.contains(track_name) {
            return false;
        }
        let Some(capabilities) = &state.capabilities else {
            return true;
        };
        let takes = capabilities.tracks.iter().any(|t| {
            t.name == track_name && t.direction == TrackDirection::Sendonly && t.kind == kind
        });
        if !takes {
            let kind = match kind {
                SessionTrackKind::Video => "video",
                SessionTrackKind::Audio => "audio",
            };
            log::warn!(
                "dropping a {kind} frame for '{track_name}': the session takes no {kind} input track by that name"
            );
        }
        takes
    }

    /// Stepped: send `pixels` in `layout` to the runtime as
    /// [`Reactor::push_video_frame`] does,
    /// converted to its RAW RGB frame in one pass, as the BGRA push methods
    /// do. A host whose frames come as RGBA or RGB passes them here rather
    /// than converting to BGRA for the core to convert again. A frame whose
    /// size does not match its dimensions, or a push outside a stepped
    /// session, is dropped with a warning.
    #[allow(clippy::too_many_arguments)]
    pub fn push_step_video_frame(
        &self,
        track_name: &str,
        pixels: &[u8],
        width: u32,
        height: u32,
        layout: PixelLayout,
        metadata: Option<&[u8]>,
        capture_time_us: Option<i64>,
    ) {
        if !self.is_stepped() {
            log::warn!(
                "dropping a video frame for '{track_name}': push_step_video_frame needs a stepped session"
            );
            return;
        }
        self.buffer_video_frame(
            track_name,
            pixels,
            width,
            height,
            layout,
            metadata,
            capture_time_us,
        );
    }

    /// Stepped: send an encoded video frame to the runtime as
    /// [`Reactor::push_video_frame`] does, its bytes as they are. `width` and
    /// `height` are the frame it decodes to; the runtime decodes a track's
    /// encoded frames as one stream, so they go in decode order and start at
    /// a keyframe. `Frame.keyframe` is set when `keyframe` says so or the
    /// bitstream marks one (an H.264 IDR, a VP8 or VP9 key frame), so `false`
    /// adds nothing rather than unmark it. A pushed frame
    /// that does not decode is answered with an `input_decode_failed` error
    /// event whose `track` names the track, and the track's next frame must be
    /// a keyframe ([`Reactor::take_input_keyframe_request`]); a
    /// step whose buffered frames do not decode is refused. An empty frame, a zero dimension,
    /// a raw `encoding` (push raw pixels with
    /// [`Reactor::push_step_video_frame`]), or a push outside a stepped session
    /// is dropped with a warning.
    #[allow(clippy::too_many_arguments)]
    pub fn push_step_encoded_video_frame(
        &self,
        track_name: &str,
        encoding: FrameEncoding,
        data: &[u8],
        width: u32,
        height: u32,
        metadata: Option<&[u8]>,
        capture_time_us: Option<i64>,
        keyframe: bool,
    ) {
        if !self.is_stepped() {
            log::warn!(
                "dropping an encoded video frame for '{track_name}': push_step_encoded_video_frame needs a stepped session"
            );
            return;
        }
        if !self.takes_step_input(track_name, SessionTrackKind::Video) {
            return;
        }
        match encoded_video_frame(encoding, data, width, height, metadata, capture_time_us) {
            Some(frame) => {
                // The track's stream is now the host's: a raw frame pushed on
                // it later starts the core's own stream again at a keyframe,
                // and none encoded here goes out between the restart and this
                // frame.
                // A keyframe by the caller's mark or by its bitstream: a host
                // that cannot tell (the native FFI marks none) still sends an
                // IDR as the keyframe it is.
                let keyframe = keyframe || frame.keyframe;
                let push = || {
                    self.push_step_input(track_name, WireTrackKind::Video, Frame { keyframe, ..frame })
                };
                #[cfg(feature = "webrtc-codecs")]
                if let Some(encoders) = &self.input_encoders {
                    return self.deferring_events(|| encoders.restart(track_name, push));
                }
                self.deferring_events(push)
            }
            None => log::warn!(
                "dropping encoded video frame for '{track_name}': {} bytes of {encoding:?} at {width}x{height} is not a frame",
                data.len()
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn buffer_video_frame(
        &self,
        track_name: &str,
        data: &[u8],
        width: u32,
        height: u32,
        layout: PixelLayout,
        metadata: Option<&[u8]>,
        capture_time_us: Option<i64>,
    ) {
        // Pushed with the step input locks held: an error raised meanwhile
        // is dispatched once they are released.
        self.deferring_events(|| {
            if !self.takes_step_input(track_name, SessionTrackKind::Video) {
                return;
            }
            #[cfg(feature = "webrtc-codecs")]
            if self.encode_video_frame(
                track_name,
                &PushedPicture {
                    pixels: data,
                    width,
                    height,
                    layout,
                    metadata,
                    capture_time_us,
                },
            ) {
                return;
            }
            match raw_video_frame(data, width, height, layout, metadata, capture_time_us) {
                Some(frame) => self.push_step_input(track_name, WireTrackKind::Video, frame),
                None => log::warn!(
                    "dropping video frame for '{track_name}': {} bytes is not {width}x{height} {layout:?}",
                    data.len()
                ),
            }
        })
    }

    /// Stepped: encode `picture` as the next frame of `track_name`'s stream and
    /// hand it to the runtime, when the connection negotiated a codec for the
    /// track's step frames and this process can encode it. `false` when the
    /// track's frames go raw: no codec negotiated, or the encoder failed (its
    /// next frame is then a keyframe, which a raw frame in between, passed
    /// through by the runtime, does not disturb).
    ///
    /// A keyframe starts the track's stream on each connection, since its
    /// encoder goes with the channel, and again after the runtime could not
    /// decode the track's frames or frames encoded for it were not sent.
    #[cfg(feature = "webrtc-codecs")]
    fn encode_video_frame(&self, track_name: &str, picture: &PushedPicture<'_>) -> bool {
        let Some(encoders) = &self.input_encoders else {
            return false;
        };
        // Read with the encoders held: a teardown that clears the codec waits
        // for this frame, whose encoded copy it then drops, or this frame sees
        // no codec and goes raw, rather than encode for a connection gone.
        let encoded = encoders.encode(
            track_name,
            || StepCodec::from_frame_encoding(self.step_frame_encoding(track_name)),
            picture,
            || self.step_inputs.take_keyframe_request(track_name),
            |frame| self.push_step_input(track_name, WireTrackKind::Video, frame),
        );
        match encoded {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(error) => {
                log::warn!(
                    "sending a video frame for '{track_name}' raw: encoding failed: {error}"
                );
                false
            }
        }
    }

    /// Stepped: an input track's transceiver, if it has one, stays mute and is
    /// not flipped; pausing it stops buffering its frames until
    /// [`Reactor::resume_track`].
    pub async fn pause_track(&self, name: &str) -> Result<(), CoreError> {
        self.ensure_ready()?;
        if !self.is_step_input(name) {
            self.peer.set_track_direction(name, false).await?;
        }
        let payload = ControlCorrelator::notification(ClientPayload::PauseTrack(PauseTrack {
            name: name.to_string(),
        }));
        // Sent and recorded as one, against a stream restart in between.
        let _track_control = self.track_control.lock().unwrap();
        self.peer.send_control(&payload)?;
        self.state
            .lock()
            .unwrap()
            .paused_tracks
            .insert(name.to_string());
        Ok(())
    }

    pub async fn resume_track(&self, name: &str) -> Result<(), CoreError> {
        self.ensure_ready()?;
        if !self.is_step_input(name) {
            self.peer.set_track_direction(name, true).await?;
        }
        let payload = ControlCorrelator::notification(ClientPayload::ResumeTrack(ResumeTrack {
            name: name.to_string(),
        }));
        // Sent and recorded as one, against a stream restart in between.
        let _track_control = self.track_control.lock().unwrap();
        self.peer.send_control(&payload)?;
        self.state.lock().unwrap().paused_tracks.remove(name);
        Ok(())
    }

    /// Aggregate congestion-control bitrate bounds for the connection, in bits
    /// per second. `None` leaves a bound at the engine's default.
    ///
    /// The bounds are remembered by the transport and reapplied on every
    /// reconnect, so they outlive the peer connection they were set on.
    ///
    /// They do *not* outlive the handle. `start_bps` exists to skip the
    /// ~300 kbps ramp a fresh connection starts from, so it is only worth
    /// setting where it can land before that ramp — which the FFI bindings
    /// cannot currently offer, since they create the handle inside `connect`.
    /// See REA-5730.
    ///
    /// This bounds the connection's budget, not any one track's share of it —
    /// see [`Reactor::set_track_bitrate`].
    pub async fn set_bitrate(
        &self,
        min_bps: Option<i32>,
        start_bps: Option<i32>,
        max_bps: Option<i32>,
    ) -> Result<(), CoreError> {
        self.peer.set_bitrate(min_bps, start_bps, max_bps).await
    }

    /// Per-sender bitrate bounds for one track, in bits per second. `None`
    /// leaves a bound at the engine's default.
    ///
    /// Raising `max_bps` is the only way past WebRTC's resolution-keyed video
    /// ceiling — 2500 kbps for anything above 960x540, which is where 720p,
    /// 1080p and 4K all land by default no matter what
    /// [`Reactor::set_bitrate`] granted the connection.
    ///
    /// Remembered and reapplied on every reconnect, like
    /// [`Reactor::set_bitrate`]. The track name is checked against the session's
    /// declared tracks once those are known; before then it is taken on trust,
    /// since there is nothing to check against yet.
    pub async fn set_track_bitrate(
        &self,
        track_name: &str,
        min_bps: Option<i32>,
        max_bps: Option<i32>,
    ) -> Result<(), CoreError> {
        let declared = self.tracks();
        if !declared.is_empty() && !declared.iter().any(|t| t.name == track_name) {
            let names: Vec<&str> = declared.iter().map(|t| t.name.as_str()).collect();
            return Err(CoreError::InvalidState(format!(
                "unknown track {track_name:?}; this session declares: {}",
                names.join(", ")
            )));
        }
        self.peer
            .set_track_bitrate(track_name, min_bps, max_bps)
            .await
    }

    /// A statistics snapshot for the live connection.
    ///
    /// Counters come from the WebRTC engine; the bitrates are derived here,
    /// against the previous call. So the first call after connecting — and the
    /// first after a reconnect — reports no rates, and a caller polling faster
    /// than [`crate::stats::MIN_RATE_WINDOW_MS`] gets them on some calls and not
    /// others. Everything else is present on every call.
    ///
    /// Fails while there is no transport to ask, rather than answering a report
    /// of zeroes that reads like a connection carrying nothing.
    pub async fn get_stats(&self) -> Result<ConnectionStats, CoreError> {
        // Checked before the engine is asked, so "not connected" reports as
        // itself rather than as whatever a closed peer connection says.
        if self.status() != ReactorStatus::Ready {
            return Err(CoreError::InvalidState(format!(
                "no connection to read statistics from (status: {})",
                self.status().as_str()
            )));
        }
        let raw = self.peer.get_stats().await?;
        Ok(self.stats.sample(&raw, self.platform.now_ms()))
    }

    /// Restart the stream of each output track whose decoder lost it since
    /// the last call (see [`FrameDecoders::take_lost_tracks`] and
    /// [`Reactor::restart_track_stream`]). Each loss is restarted once; a
    /// restart that did not all go out is reported lost again, for the next
    /// result to retry from the start.
    fn restart_lost_tracks(&self) {
        for name in self.frame_decoders.take_lost_tracks() {
            if let Err(error) = self.restart_track_stream(&name) {
                log::warn!("restarting the stream of track '{name}' failed: {error}");
                self.frame_decoders.restore_lost_track(&name);
            }
        }
    }

    /// Restart output track `name`'s encoded step frames on this connection:
    /// pause and resume it on the control channel, and the runtime starts its
    /// next frames at a keyframe. For a host that decodes the tracks itself
    /// ([`ReactorOptions::pass_encoded_step_frames`]) when one of its
    /// decoders lost a stream; the core does this on its own for the tracks
    /// it decodes.
    ///
    /// The track keeps the state its caller gave it: a track the caller
    /// paused is resumed and paused again, and neither the transceiver nor
    /// [`Reactor::paused_tracks`] changes. A [`Reactor::pause_track`] or
    /// [`Reactor::resume_track`] waits for the restart, so its own message
    /// comes last. On an error the runtime may hold the track paused until a
    /// restart goes out whole.
    pub fn restart_track_stream(&self, name: &str) -> Result<(), CoreError> {
        let _track_control = self.track_control.lock().unwrap();
        let paused = self.state.lock().unwrap().paused_tracks.contains(name);
        let pause = ClientPayload::PauseTrack(PauseTrack {
            name: name.to_string(),
        });
        let resume = ClientPayload::ResumeTrack(ResumeTrack {
            name: name.to_string(),
        });
        let order = if paused {
            [resume, pause]
        } else {
            [pause, resume]
        };
        for payload in order {
            self.peer
                .send_control(&ControlCorrelator::notification(payload))?;
        }
        Ok(())
    }

    pub fn paused_tracks(&self) -> HashSet<String> {
        self.state.lock().unwrap().paused_tracks.clone()
    }

    /// The tracks the runtime declared for this session.
    ///
    /// Empty until the session is accepted and its capabilities arrive, and
    /// emptied again on disconnect — so a binding can read this instead of having
    /// to catch the capabilities event and hold onto it.
    pub fn tracks(&self) -> Vec<TrackCapability> {
        self.state.lock().unwrap().tracks.clone()
    }

    async fn auto_resume_recv_tracks(&self) {
        let recv_tracks: Vec<String> = {
            let state = self.state.lock().unwrap();
            state
                .tracks
                .iter()
                .filter(|t| t.direction == TrackDirection::Recvonly)
                .map(|t| t.name.clone())
                .collect()
        };
        for name in recv_tracks {
            if let Err(error) = self.resume_track(&name).await {
                log::warn!("auto-resume of track '{name}' failed: {error}");
            }
        }
    }

    /// Send a control-channel request and wait for its correlated response,
    /// returning the raw decoded `reactor_wire.v1` server payload for the
    /// caller to interpret (the possible variants differ per request kind).
    async fn control_request(
        &self,
        method: &'static str,
        payload: ClientPayload,
        request_timeout: Duration,
    ) -> Result<ServerPayload, CoreError> {
        let pending = self.control.begin(payload);
        if let Err(error) = self.peer.send_control(&pending.payload) {
            self.control.cancel(&pending.request_id);
            return Err(error);
        }
        match timeout(&self.platform, request_timeout, method, pending.receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_cancelled)) => Err(CoreError::Aborted),
            Err(timeout_error) => {
                self.control.cancel(&pending.request_id);
                Err(timeout_error)
            }
        }
    }

    // ------------------------------------------------------------------
    // Recording
    // ------------------------------------------------------------------

    pub async fn request_clip(&self, duration_seconds: f64) -> Result<Clip, CoreError> {
        if !duration_seconds.is_finite() || duration_seconds <= 0.0 {
            return Err(CoreError::Recording {
                code: codes::BAD_REQUEST.to_string(),
                message: "duration_seconds must be a positive finite number".to_string(),
            });
        }
        self.dispatch_clip_request(
            "requestClip",
            ClientPayload::RequestClip(RequestClip { duration_seconds }),
        )
        .await
    }

    pub async fn request_recording(&self) -> Result<Clip, CoreError> {
        self.dispatch_clip_request(
            "requestRecording",
            ClientPayload::RequestRecording(RequestRecording {}),
        )
        .await
    }

    async fn dispatch_clip_request(
        &self,
        method: &'static str,
        payload: ClientPayload,
    ) -> Result<Clip, CoreError> {
        if self.status() != ReactorStatus::Ready {
            return Err(CoreError::Recording {
                code: codes::INVALID_STATE.to_string(),
                message: format!("cannot request clip while status is {}", self.status()),
            });
        }
        let response = self
            .control_request(method, payload, self.options.clip_request_timeout)
            .await;
        match response {
            Ok(ServerPayload::ClipReady(ready)) => {
                Ok(clip_from_ready(ready, self.coordinator.api_url()))
            }
            Ok(ServerPayload::ClipFailed(failed)) => Err(CoreError::Recording {
                code: clip_failed_code(&failed.reason).to_string(),
                message: failed.reason,
            }),
            Ok(ServerPayload::Error(e)) => Err(CoreError::Recording {
                code: e.code,
                message: e.message,
            }),
            Ok(_) => Err(CoreError::decode(format!(
                "unexpected control response for {method}"
            ))),
            // A generic timeout still needs to surface as the documented
            // Recording/REQUEST_TIMEOUT code callers already match on.
            Err(CoreError::Timeout(_)) => Err(CoreError::Recording {
                code: codes::REQUEST_TIMEOUT.to_string(),
                message: "clip request timed out".to_string(),
            }),
            Err(error) => Err(error),
        }
    }

    // ------------------------------------------------------------------
    // Uploads
    // ------------------------------------------------------------------

    pub async fn upload_file(
        &self,
        name: &str,
        mime_type: &str,
        bytes: Vec<u8>,
    ) -> Result<FileRef, CoreError> {
        self.ensure_ready()?;
        let session_id = self
            .session_id()
            .ok_or_else(|| CoreError::InvalidState("upload_file() without a session".into()))?;
        if bytes.is_empty() {
            return Err(CoreError::InvalidState(
                "upload_file() called with an empty file".into(),
            ));
        }
        let size = bytes.len() as u64;
        let upload = self
            .coordinator
            .create_upload(
                &session_id,
                &CreateUploadRequest {
                    name: name.to_string(),
                    size,
                    mime_type: mime_type.to_string(),
                },
            )
            .await?;

        let response = self
            .http
            .request(crate::http::HttpRequest {
                method: crate::http::Method::Put,
                url: upload.presigned_url.clone(),
                headers: vec![("Content-Type".to_string(), mime_type.to_string())],
                body: Some(bytes),
            })
            .await?;
        crate::http::check_status(&response, "presigned upload")?;

        let file_ref = FileRef {
            upload_id: upload.presigned_id,
            name: name.to_string(),
            mime_type: mime_type.to_string(),
            size,
        };

        if self.status() == ReactorStatus::Ready {
            let payload =
                ControlCorrelator::notification(ClientPayload::FileUploaded(FileUploaded {
                    upload_id: file_ref.upload_id.clone(),
                    name: file_ref.name.clone(),
                    mime_type: file_ref.mime_type.clone(),
                    size: file_ref.size as i64,
                }));
            let _ = self.peer.send_control(&payload);
        }
        Ok(file_ref)
    }

    // ------------------------------------------------------------------
    // Keep-alive
    // ------------------------------------------------------------------

    /// Run a periodic ping loop for the lifetime of the current connection.
    ///
    /// Callers (e.g. the FFI layer) spawn this as a background task after
    /// `connect()` or `reconnect()` returns `Ok`.  It exits automatically
    /// when the connection closes or a new `connect`/`reconnect` starts.
    ///
    /// Disabled when `ReactorOptions::heartbeat_interval` is zero.
    pub async fn run_heartbeat(&self) {
        let interval = self.options.heartbeat_interval;
        if interval.is_zero() {
            return;
        }
        let my_epoch = self.state.lock().unwrap().heartbeat_epoch;
        loop {
            let (current_epoch, ready) = {
                let state = self.state.lock().unwrap();
                let ready = !state.closing && state.status == ReactorStatus::Ready;
                (state.heartbeat_epoch, ready)
            };
            if current_epoch != my_epoch || !ready {
                break;
            }
            // Ping immediately on each pass, before sleeping — a runtime's
            // liveness timeout (e.g. 20s) can be shorter than `interval`
            // (default 10s), so waiting a full interval before the first
            // ping risks the runtime closing the connection first.
            if let Err(e) = self.ping() {
                // A transport that isn't open is the expected outcome of
                // racing a concurrent disconnect/teardown, not a genuine
                // failure — don't scare a console watcher with a `warn`.
                match e {
                    CoreError::InvalidState(_) => {
                        log::debug!("[reactor] heartbeat ping skipped: {e}")
                    }
                    _ => log::warn!("[reactor] heartbeat ping failed: {e}"),
                }
            }
            self.platform.sleep(interval).await;
        }
    }

    // ------------------------------------------------------------------
    // Client stats
    // ------------------------------------------------------------------

    /// Send a client-stats batch to the runtime every
    /// [`ReactorOptions::client_stats_interval`] for the lifetime of the
    /// current connection: a reading per negotiated track and the
    /// connection-wide reading, built by [`ClientStatsReporter`] and
    /// [`client_connection_stat`]. The time to connect rides the first batch
    /// actually sent.
    ///
    /// Spawned alongside [`Reactor::run_heartbeat`], on the same terms: after
    /// `connect()` or `reconnect()` returns `Ok`, exiting when the connection
    /// closes or a new `connect`/`reconnect` starts. The browser SDK reads
    /// `getStats()` itself and does not run this.
    ///
    /// Waits an interval before the first batch, so it has a baseline to take
    /// bitrates against. A tick whose engine read fails is skipped; a batch with
    /// nothing in it at all is not sent.
    pub async fn run_client_stats(&self) {
        let interval = self.options.client_stats_interval;
        if interval.is_zero() {
            return;
        }
        let my_epoch = self.state.lock().unwrap().heartbeat_epoch;
        let current = || {
            let state = self.state.lock().unwrap();
            state.heartbeat_epoch == my_epoch
                && !state.closing
                && state.status == ReactorStatus::Ready
        };
        // This connection's stage times; a newer connection's are not this
        // reporter's to send.
        let generation = self.stage_times.generation();
        let message_generation = self.message_times.generation();
        let mut reporter = ClientStatsReporter::new();
        let mut message_reporter = MessageStageReporter::new();
        let mut sent_connect_time = false;
        // Fixed for the connection, sent on every batch so any one reading
        // can be grouped on its own.
        let environment = self.client_environment();
        let mut sent_environment = false;
        loop {
            self.platform.sleep(interval).await;
            if !current() {
                break;
            }
            let raw = match self.peer.get_stats().await {
                Ok(raw) => raw,
                Err(e) => {
                    log::debug!("[reactor] client stats read skipped: {e}");
                    continue;
                }
            };
            // The read awaited: a reconnect in the meantime means this report
            // is the old connection's, and must not go out on the new one.
            if !current() {
                break;
            }
            let (tracks, paused, time_to_connect_ms) = {
                let state = self.state.lock().unwrap();
                (
                    state.track_mapping.clone(),
                    state.paused_tracks.clone(),
                    state.time_to_connect_ms.filter(|_| !sent_connect_time),
                )
            };
            let now = self.platform.now_ms();
            let Some(sdk_stages) = self.stage_times.take_from(generation) else {
                break;
            };
            let Some(sdk_message_stages) = self.message_times.take_from(message_generation) else {
                self.stage_times.give_back(generation, sdk_stages);
                break;
            };
            let mut track_stats = reporter.track_stats(&raw, &tracks, &paused, now);
            let unmatched = add_sdk_stages(&mut track_stats, sdk_stages.clone());
            let mut connection_stat =
                client_connection_stat(&raw, time_to_connect_ms, &environment, now);
            let mut message_stages = message_reporter.stages(raw.data_chunking);
            message_stages.extend(sdk_message_stages.iter().cloned());
            sort_message_stages(&mut message_stages);
            connection_stat.message_stages = message_stages;
            // A batch with no reading goes out once, for the environment it
            // carries: a connection with no media, or none measured yet,
            // still says what it runs on.
            if track_stats.is_empty()
                && connection_stat.metrics.is_empty()
                && connection_stat.message_stages.is_empty()
                && sent_environment
            {
                self.stage_times.give_back(generation, sdk_stages);
                self.message_times
                    .give_back(message_generation, sdk_message_stages);
                continue;
            }
            match self.client_stats(track_stats, Some(connection_stat)) {
                Ok(()) => {
                    reporter.commit();
                    message_reporter.commit();
                    // A track the engine has no reading for yet keeps its
                    // stages for a batch that has one.
                    self.stage_times.give_back(generation, unmatched);
                    sent_connect_time |= time_to_connect_ms.is_some();
                    sent_environment = true;
                }
                Err(e) => {
                    self.stage_times.give_back(generation, sdk_stages);
                    self.message_times
                        .give_back(message_generation, sdk_message_stages);
                    log::debug!("[reactor] client stats send skipped: {e}");
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Internals
    // ------------------------------------------------------------------

    fn signaling(&self, session_id: &str) -> WebRtcSignaling {
        WebRtcSignaling::new(
            self.http.clone(),
            self.auth.clone(),
            self.platform.clone(),
            session_id.to_string(),
            self.coordinator.transport_base_url(session_id),
            self.coordinator.client_info().clone(),
            PollConfig {
                max_attempts: self.state.lock().unwrap().sdp_max_attempts,
                ..self.options.sdp_poll
            },
        )
    }

    /// Run the ICE trickle flush loop for the lifetime of this reactor.
    ///
    /// Callers (e.g. the FFI layer) spawn this **once per handle**, next to
    /// the peer-event pump — not per connect: `flush_ice` re-reads session,
    /// connection id and `ice_ready` from state on every wake, so the loop
    /// needs no epoch and no restarting across reconnects.
    ///
    /// It exists because a flush must never run inside the peer-event intake.
    /// The pump is one sequential loop and every flush is a coordinator POST,
    /// so on a high-latency link a candidate burst trickling in during
    /// connect costs one round trip per candidate — measured 46 candidates ×
    /// ~1s RTT on an Android emulator, past the 30s readiness gate, while the
    /// `Connected`/`DataChannelOpen`/`ControlChannelOpen` events that would
    /// have opened it sat queued behind them (REA-7305). On this task the
    /// POSTs serialize against nothing but themselves: the channel's single
    /// buffered signal collapses a burst, and every wake drains whatever has
    /// accumulated since the last POST.
    pub async fn run_ice_flush(&self) {
        let Some(mut wake) = self.ice_flush_rx.lock().unwrap().take() else {
            log::warn!("run_ice_flush spawned twice; ignoring the extra spawn");
            return;
        };
        while wake.next().await.is_some() {
            self.flush_ice_current_session().await;
        }
    }

    /// Wake the flush loop, if the embedder spawned it. A full buffer means a
    /// wake is already pending — `flush_ice` drains every buffered candidate,
    /// so a dropped signal loses nothing.
    fn notify_ice_flush(&self) {
        let _ = self.ice_flush_tx.lock().unwrap().try_send(());
    }

    async fn flush_ice_current_session(&self) {
        let session_id = match self.session_id() {
            Some(id) => id,
            None => return,
        };
        let signaling = self.signaling(&session_id);
        self.flush_ice(&signaling).await;
    }

    async fn flush_ice(&self, signaling: &WebRtcSignaling) {
        let (candidates, is_final, connection_id) = {
            let mut state = self.state.lock().unwrap();
            let Some(connection_id) = state.connection_id else {
                return;
            };
            if !state.ice_ready {
                return;
            }
            let candidates = std::mem::take(&mut state.ice_buffer);
            let is_final = state.ice_gathering_complete && !state.ice_final_sent;
            if candidates.is_empty() && !is_final {
                return;
            }
            if is_final {
                state.ice_final_sent = true;
            }
            (candidates, is_final, connection_id)
        };
        if let Err(error) = signaling
            .send_ice_candidates(connection_id, &candidates, is_final)
            .await
        {
            log::warn!("failed to send ICE candidates: {error}");
        }
    }

    fn ensure_ready(&self) -> Result<(), CoreError> {
        let status = self.status();
        if status != ReactorStatus::Ready {
            return Err(CoreError::InvalidState(format!(
                "operation requires ready status, currently {status}"
            )));
        }
        Ok(())
    }

    fn set_status(&self, status: ReactorStatus) {
        let changed = {
            let mut state = self.state.lock().unwrap();
            if state.status == status {
                false
            } else {
                state.status = status;
                if status == ReactorStatus::Ready {
                    let now = self.platform.now_ms();
                    state.time_to_connect_ms = state
                        .connect_started_ms
                        .map(|started| (now - started).max(0.0));
                }
                true
            }
        };
        if changed {
            self.dispatcher
                .dispatch(ReactorEvent::StatusChanged(status));
        }
    }

    /// Publish a failure on the event stream.
    ///
    /// Takes the details rather than picking a code, so the event and the failed
    /// call it came from report the same one. The call sites that have a
    /// `CoreError` pass `error.details(Some(operation))`; the two that do not —
    /// a transport that dropped on its own, and a code the platform sent
    /// unprompted — build theirs with `ErrorDetails::new`.
    fn emit_error(&self, details: ErrorDetails) {
        let error = ReactorError {
            details,
            timestamp_ms: self.platform.now_ms(),
        };
        self.state.lock().unwrap().last_error = Some(error.clone());
        // Held back while this thread holds the step input locks.
        let key = self as *const Self as usize;
        let mut event = Some(ReactorEvent::Error(error));
        DEFERRED_EVENTS.with(|deferred| {
            if let Some((_, events)) = deferred.borrow_mut().iter_mut().find(|(k, _)| *k == key) {
                events.extend(event.take());
            }
        });
        if let Some(event) = event {
            self.dispatcher.dispatch(event);
        }
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

/// Add the stages the SDK timed to the reading of the track they belong to,
/// in trip order, and return those of a track with no reading in the batch:
/// a frame can be timed before the engine reports its stream, and its stages
/// wait for a batch that has one.
fn add_sdk_stages(
    stats: &mut [ClientTrackStat],
    mut sdk: HashMap<String, Vec<FrameStage>>,
) -> HashMap<String, Vec<FrameStage>> {
    for stat in stats.iter_mut() {
        if let Some(stages) = sdk.remove(&stat.track_name) {
            stat.frame_stages.extend(stages);
            sort_stages(&mut stat.frame_stages);
        }
    }
    sdk
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;

    use futures::StreamExt;

    use crate::http::{AuthProvider, AuthRequest, HttpClient, HttpRequest, HttpResponse, Method};
    use crate::peer::{PeerTransport, PreparedOffer};
    use crate::protocol::session::TrackCapability;
    use crate::protocol::webrtc::IceServer;
    use crate::runtime::Platform;
    use crate::state::ReactorStatus;
    use crate::{BoxFut, SharedAuth, SharedHttp, SharedPeer, SharedPlatform};

    // ── Minimal mocks ─────────────────────────────────────────────────────────

    #[derive(Default)]
    struct TestPlatform;

    impl Platform for TestPlatform {
        fn sleep(&self, d: Duration) -> BoxFut<'static, ()> {
            Box::pin(tokio::time::sleep(d))
        }
        fn now_ms(&self) -> f64 {
            0.0
        }
    }

    struct NoAuth;

    #[async_trait::async_trait]
    impl AuthProvider for NoAuth {
        async fn jwt(&self, _request: &AuthRequest) -> Result<Option<String>, CoreError> {
            Ok(None)
        }
    }

    /// HTTP mock that never resolves — simulates a slow coordinator.
    struct PendingHttp;

    #[async_trait::async_trait]
    impl HttpClient for PendingHttp {
        async fn request(&self, _req: HttpRequest) -> Result<HttpResponse, CoreError> {
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    /// Records every request it sees, answers a DELETE (session termination) with
    /// success, and fails anything else fast — a reconnect's later steps (ICE
    /// servers, signaling) do not need to actually succeed for these tests, only
    /// to not hang, so whether `terminate_session` was reached is observable
    /// without driving a whole connection to `Ready`.
    #[derive(Default)]
    struct RecordingHttp {
        requests: std::sync::Mutex<Vec<(Method, String)>>,
    }

    impl RecordingHttp {
        fn delete_count(&self) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| *m == Method::Delete)
                .count()
        }

        fn saw_any_request(&self) -> bool {
            !self.requests.lock().unwrap().is_empty()
        }
    }

    #[async_trait::async_trait]
    impl HttpClient for RecordingHttp {
        async fn request(&self, req: HttpRequest) -> Result<HttpResponse, CoreError> {
            self.requests
                .lock()
                .unwrap()
                .push((req.method, req.url.clone()));
            match req.method {
                Method::Delete => Ok(HttpResponse {
                    status: 204,
                    headers: vec![],
                    body: vec![],
                }),
                _ => Err(CoreError::Http("RecordingHttp: no route".into())),
            }
        }
    }

    struct NullPeer;

    #[async_trait::async_trait]
    impl PeerTransport for NullPeer {
        async fn prepare(
            &self,
            _: &[IceServer],
            _: &[TrackCapability],
        ) -> Result<PreparedOffer, CoreError> {
            Ok(PreparedOffer {
                sdp_offer: String::new(),
                track_mapping: vec![],
            })
        }
        async fn set_remote_description(&self, _: &str) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_data(&self, _: &[u8], _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_control(&self, _: &[u8]) -> Result<(), CoreError> {
            Ok(())
        }
        async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        async fn close(&self) -> Result<(), CoreError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct RecordingPeer {
        sent_control: Mutex<Vec<Vec<u8>>>,
    }

    #[async_trait::async_trait]
    impl PeerTransport for RecordingPeer {
        async fn prepare(
            &self,
            _: &[IceServer],
            _: &[TrackCapability],
        ) -> Result<PreparedOffer, CoreError> {
            Ok(PreparedOffer {
                sdp_offer: String::new(),
                track_mapping: vec![],
            })
        }
        async fn set_remote_description(&self, _: &str) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_data(&self, _: &[u8], _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_control(&self, payload: &[u8]) -> Result<(), CoreError> {
            self.sent_control.lock().unwrap().push(payload.to_vec());
            Ok(())
        }
        async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        async fn close(&self) -> Result<(), CoreError> {
            Ok(())
        }
    }

    /// A command past the runtime's advertised limit, refused by the channel
    /// itself, surfaces exactly like one refused by the size check before the
    /// send: `MessageTooLarge` to the caller and no error event.
    #[tokio::test]
    async fn a_command_the_channel_refuses_as_too_large_emits_no_error_event() {
        struct TooLargePeer;

        #[async_trait::async_trait]
        impl PeerTransport for TooLargePeer {
            async fn prepare(
                &self,
                _: &[IceServer],
                _: &[TrackCapability],
            ) -> Result<PreparedOffer, CoreError> {
                Ok(PreparedOffer {
                    sdp_offer: String::new(),
                    track_mapping: vec![],
                })
            }
            async fn set_remote_description(&self, _: &str) -> Result<(), CoreError> {
                Ok(())
            }
            fn send_data(&self, payload: &[u8], _: bool) -> Result<(), CoreError> {
                Err(CoreError::MessageTooLarge {
                    size: payload.len(),
                    max: 1,
                })
            }
            fn send_control(&self, _: &[u8]) -> Result<(), CoreError> {
                Ok(())
            }
            async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
                Ok(())
            }
            async fn close(&self) -> Result<(), CoreError> {
                Ok(())
            }
        }

        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: Arc::new(PendingHttp) as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: Arc::new(TooLargePeer) as SharedPeer,
            },
            ReactorOptions::new("http://localhost", "test-model"),
        ));
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;
        let mut events = reactor.subscribe();

        let generation = reactor.message_times.generation();
        let now = reactor.monotonic_ms();
        let entry = CommandEntry {
            entered_ms: now,
            parsed_ms: now,
        };

        let refused = reactor
            .send_command_from("big", json!({}), None, Some(entry))
            .await;
        assert!(matches!(refused, Err(CoreError::MessageTooLarge { .. })));
        // The command never left, so none of its stages count: every stage
        // counts the same commands.
        assert!(reactor
            .message_times
            .take_from(generation)
            .unwrap()
            .is_empty());
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(event, ReactorEvent::Error(_)),
                "a too-large refusal emitted an error event"
            );
        }
    }

    /// A command the channel took and the model answered counts once in each
    /// stage the SDK times: from `send_command_from`'s binding entry to the
    /// reply returned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_command_counts_once_in_each_sdk_stage() {
        let reactor = make_reactor();
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;
        let generation = reactor.message_times.generation();
        let now = reactor.monotonic_ms();
        let entry = CommandEntry {
            entered_ms: now,
            parsed_ms: now,
        };

        let r = reactor.clone();
        let call = tokio::spawn(async move {
            r.send_command_from("get_state", json!({}), None, Some(entry))
                .await
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
        reactor.on_data_message(&encode_data_response(
            "data_1",
            data_server_message::Payload::Message(ModelMessage {
                r#type: "get_state_reply".into(),
                data: None,
            }),
        ));
        tokio::time::timeout(Duration::from_millis(300), call)
            .await
            .expect("send_command should resolve")
            .unwrap()
            .unwrap();

        let mut stages = reactor.message_times.take_from(generation).unwrap();
        sort_message_stages(&mut stages);
        let names: Vec<_> = stages.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                message_stages::FFI_PARSE,
                message_stages::SPAWN,
                message_stages::BUILD,
                message_stages::ENCODE,
                message_stages::REPLY_DECODE,
                message_stages::DELIVERY,
            ]
        );
        assert!(stages.iter().all(|s| s.messages == 1 && s.total_ms >= 0.0));
    }

    /// From the second batch on, the connection's reading carries the data
    /// channel's stages over the window since the batch before, with each
    /// part naming its stage.
    #[tokio::test]
    async fn client_stats_carry_the_data_channels_stages() {
        let peer = Arc::new(StatsPeer::default());
        let reactor = make_reactor_with_stats_peer(peer.clone(), Duration::from_millis(20));

        let r = reactor.clone();
        let task = tokio::spawn(async move { r.run_client_stats().await });
        tokio::time::sleep(Duration::from_millis(110)).await;
        reactor.state.lock().unwrap().heartbeat_epoch += 1;
        tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("the reporter exits when the epoch changes")
            .unwrap();

        let batches = sent_client_stats(&peer);
        assert!(batches.len() >= 2, "got {} batch(es)", batches.len());
        let first = batches[0].connection_stat.as_ref().unwrap();
        assert!(first.message_stages.is_empty());
        let second = batches[1].connection_stat.as_ref().unwrap();
        let stage = |name: &str| {
            second
                .message_stages
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("no {name} stage"))
        };
        assert_eq!(stage("queue_wait").messages, 2);
        assert!((stage("queue_wait").total_ms - 2.0).abs() < 1e-9);
        assert_eq!(stage("queue_wait").part_of, "");
        assert_eq!(stage("first_native").part_of, "queue_wait");
    }

    /// A command the model answered with an error was received and resolved
    /// like any reply, so it counts in `delivery` as in the stages before it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_command_answered_with_an_error_counts_in_delivery() {
        let reactor = make_reactor();
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;
        let generation = reactor.message_times.generation();

        let r = reactor.clone();
        let call = tokio::spawn(async move { r.send_command("get_state", json!({}), None).await });
        tokio::time::sleep(Duration::from_millis(5)).await;
        reactor.on_data_message(&encode_data_response(
            "data_1",
            data_server_message::Payload::Error(crate::protocol::wire::v1::common::Error {
                code: "BAD_COMMAND".into(),
                message: "rejected".into(),
                track: None,
                stream_id: None,
            }),
        ));
        let result = tokio::time::timeout(Duration::from_millis(300), call)
            .await
            .expect("send_command should resolve")
            .unwrap();
        assert!(matches!(result, Err(CoreError::CommandRequest { .. })));

        let stages = reactor.message_times.take_from(generation).unwrap();
        for name in [
            message_stages::BUILD,
            message_stages::ENCODE,
            message_stages::REPLY_DECODE,
            message_stages::DELIVERY,
        ] {
            let stage = stages.iter().find(|s| s.name == name);
            assert_eq!(stage.map(|s| s.messages), Some(1), "{name}");
        }
    }

    /// REA-7305: ICE intake must never wait on the flush POST inline. With
    /// `ice_ready` set and a coordinator that never answers (`PendingHttp`),
    /// handling a candidate or the end-of-gathering marker has to return
    /// immediately — the POST is `run_ice_flush`'s job, off the intake path.
    /// Before the fix both calls below pended forever.
    #[tokio::test]
    async fn ice_event_intake_never_awaits_the_flush_post() {
        let reactor = make_reactor();
        {
            let mut state = reactor.state.lock().unwrap();
            state.session_id = Some("session".to_string());
            state.connection_id = Some(7);
            state.ice_ready = true;
        }

        let candidate = IceCandidate {
            candidate: "candidate:1 1 udp 2122260223 192.0.2.1 34567 typ host".to_string(),
            sdp_mid: None,
            sdp_mline_index: None,
        };
        tokio::time::timeout(
            Duration::from_millis(50),
            reactor.handle_peer_event(PeerEvent::IceCandidate(candidate)),
        )
        .await
        .expect("IceCandidate intake blocked on the flush POST");
        tokio::time::timeout(
            Duration::from_millis(50),
            reactor.handle_peer_event(PeerEvent::IceGatheringComplete),
        )
        .await
        .expect("IceGatheringComplete intake blocked on the flush POST");

        let state = reactor.state.lock().unwrap();
        assert_eq!(state.ice_buffer.len(), 1, "the candidate was not buffered");
        assert!(state.ice_gathering_complete);
    }

    /// Answers every POST with 204 and records its URL and body, holding the
    /// first one until the test releases it, so what arrives while a flush
    /// is in flight can be observed.
    struct HeldIceHttp {
        requests: std::sync::Mutex<Vec<(String, Value)>>,
        posted: tokio::sync::Notify,
        release_first: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl HttpClient for HeldIceHttp {
        async fn request(&self, req: HttpRequest) -> Result<HttpResponse, CoreError> {
            let body = serde_json::from_slice(req.body.as_deref().unwrap_or(b"null")).unwrap();
            let first = {
                let mut requests = self.requests.lock().unwrap();
                requests.push((req.url, body));
                requests.len() == 1
            };
            self.posted.notify_one();
            if first {
                self.release_first.notified().await;
            }
            Ok(HttpResponse {
                status: 204,
                headers: vec![],
                body: vec![],
            })
        }
    }

    /// The flush loop is what actually delivers the candidates intake buffers:
    /// they reach `/ice_candidates`, the end-of-gathering flag rides the last
    /// request, and whatever arrives while a POST is in flight goes out as one
    /// follow-up flush rather than one POST per candidate.
    #[tokio::test]
    async fn the_flush_loop_delivers_a_burst_in_one_follow_up_post() {
        let http = Arc::new(HeldIceHttp {
            requests: std::sync::Mutex::new(Vec::new()),
            posted: tokio::sync::Notify::new(),
            release_first: tokio::sync::Notify::new(),
        });
        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: http.clone() as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: Arc::new(NullPeer) as SharedPeer,
            },
            ReactorOptions::new("http://localhost", "test-model"),
        ));
        {
            let mut state = reactor.state.lock().unwrap();
            state.session_id = Some("session".to_string());
            state.connection_id = Some(7);
            state.ice_ready = true;
        }
        let r = reactor.clone();
        let flush = tokio::spawn(async move { r.run_ice_flush().await });
        let candidate = |n: u32| IceCandidate {
            candidate: format!("candidate:{n} 1 udp 2122260223 192.0.2.1 3456{n} typ host"),
            sdp_mid: None,
            sdp_mline_index: None,
        };
        let wait_for_post = || async {
            tokio::time::timeout(Duration::from_secs(1), http.posted.notified())
                .await
                .expect("no POST reached the coordinator");
        };

        reactor
            .handle_peer_event(PeerEvent::IceCandidate(candidate(1)))
            .await;
        wait_for_post().await;
        // The first POST is held: everything from here on arrives mid-flush.
        for n in 2..=4 {
            reactor
                .handle_peer_event(PeerEvent::IceCandidate(candidate(n)))
                .await;
        }
        reactor
            .handle_peer_event(PeerEvent::IceGatheringComplete)
            .await;
        assert_eq!(http.requests.lock().unwrap().len(), 1);

        http.release_first.notify_one();
        wait_for_post().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let requests = http.requests.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            2,
            "a burst must coalesce into one follow-up POST"
        );
        for (url, _) in &requests {
            assert!(url.ends_with("/connections/7/ice_candidates"), "{url}");
        }
        let count = |body: &Value| body["candidates"].as_array().unwrap().len();
        assert_eq!(count(&requests[0].1), 1);
        assert_eq!(requests[0].1["is_final"], json!(false));
        assert_eq!(count(&requests[1].1), 3);
        assert_eq!(requests[1].1["is_final"], json!(true));
        flush.abort();
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn make_reactor() -> Arc<Reactor> {
        make_reactor_opts(ReactorOptions::new("http://localhost", "test-model"))
    }

    fn make_reactor_heartbeat(interval: Duration) -> Arc<Reactor> {
        let mut opts = ReactorOptions::new("http://localhost", "test-model");
        opts.heartbeat_interval = interval;
        make_reactor_opts(opts)
    }

    fn make_reactor_opts(opts: ReactorOptions) -> Arc<Reactor> {
        Arc::new(Reactor::new(
            ReactorDeps {
                http: Arc::new(PendingHttp) as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: Arc::new(NullPeer) as SharedPeer,
            },
            opts,
        ))
    }

    fn make_reactor_with_http(http: Arc<RecordingHttp>) -> Arc<Reactor> {
        Arc::new(Reactor::new(
            ReactorDeps {
                http: http as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: Arc::new(NullPeer) as SharedPeer,
            },
            ReactorOptions::new("http://localhost", "test-model"),
        ))
    }

    fn make_reactor_with_peer(peer: Arc<RecordingPeer>) -> Arc<Reactor> {
        Arc::new(Reactor::new(
            ReactorDeps {
                http: Arc::new(PendingHttp) as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: peer as SharedPeer,
            },
            ReactorOptions::new("http://localhost", "test-model"),
        ))
    }

    /// Wait for the first `StatusChanged` event that matches `expected`.
    async fn wait_for_status(
        events: &mut futures::channel::mpsc::UnboundedReceiver<ReactorEvent>,
        expected: ReactorStatus,
    ) {
        let got = tokio::time::timeout(Duration::from_millis(500), async {
            while let Some(ev) = events.next().await {
                if let ReactorEvent::StatusChanged(s) = ev {
                    if s == expected {
                        return true;
                    }
                }
            }
            false
        })
        .await;
        assert!(
            matches!(got, Ok(true)),
            "timed out waiting for StatusChanged({expected:?})"
        );
    }

    // ── Race condition: connect() guard is atomic ─────────────────────────────

    /// The guard check (`status == Disconnected`) and the status update
    /// (`status = Connecting`) happen in the **same** lock acquisition.
    /// This test verifies that a second concurrent `connect()` is rejected
    /// because the first one already atomically set the status.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_connect_second_call_rejected() {
        let reactor = make_reactor();
        let mut events = reactor.subscribe();

        let r = reactor.clone();
        let h = tokio::spawn(async move {
            let _ = r.connect(ConnectOptions::default()).await;
        });

        // Wait until the Connecting event is dispatched (fired synchronously
        // after the status lock is released, before the first HTTP await).
        wait_for_status(&mut events, ReactorStatus::Connecting).await;

        let result = reactor.connect(ConnectOptions::default()).await;
        assert!(
            matches!(result, Err(CoreError::InvalidState(_))),
            "concurrent connect() must be rejected, got {result:?}"
        );

        h.abort();
    }

    /// connect() while already Waiting (mid-connect) must be rejected.
    #[tokio::test]
    async fn connect_while_waiting_is_rejected() {
        let reactor = make_reactor();
        reactor.state.lock().unwrap().status = ReactorStatus::Waiting;
        let result = reactor.connect(ConnectOptions::default()).await;
        assert!(matches!(result, Err(CoreError::InvalidState(_))));
    }

    /// connect() while Ready must be rejected.
    #[tokio::test]
    async fn connect_while_ready_is_rejected() {
        let reactor = make_reactor();
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;
        let result = reactor.connect(ConnectOptions::default()).await;
        assert!(matches!(result, Err(CoreError::InvalidState(_))));
    }

    // ── REA-5659: a concurrent teardown racing finish_transport ────────────────

    /// Plays a connect all the way to `poll_sdp_answer`, and on that request —
    /// deterministically, no real concurrency needed — fires a `Failed`
    /// `connectionstatechange` into the reactor before answering. Reproduces the
    /// exact race from the bug report: `on_peer_connection_state`'s teardown
    /// (`peer.close()`) runs while `finish_transport` is still awaiting the SDP
    /// answer, so by the time it comes back the transport is already gone.
    struct TeardownRacingHttp {
        // Set once the reactor exists, so the GET handler below can drive it.
        // Weak: the fake must not be what keeps the reactor alive.
        reactor: std::sync::Mutex<Option<std::sync::Weak<Reactor>>>,
    }

    impl TeardownRacingHttp {
        fn new() -> Self {
            Self {
                reactor: std::sync::Mutex::new(None),
            }
        }

        fn arm(&self, reactor: &Arc<Reactor>) {
            *self.reactor.lock().unwrap() = Some(Arc::downgrade(reactor));
        }
    }

    #[async_trait::async_trait]
    impl HttpClient for TeardownRacingHttp {
        async fn request(&self, req: HttpRequest) -> Result<HttpResponse, CoreError> {
            let json = |body: &str| {
                Ok(HttpResponse {
                    status: 200,
                    headers: vec![],
                    body: body.as_bytes().to_vec(),
                })
            };
            if req.url.ends_with("/ice_servers") {
                return json(r#"{"ice_servers": []}"#);
            }
            if req.method == Method::Post && req.url.ends_with("/sessions") {
                return json(r#"{"session_id": "sess_1", "state": "CREATED"}"#);
            }
            if req.method == Method::Get && req.url.ends_with("/sessions/sess_1") {
                return json(
                    r#"{
                        "session_id": "sess_1",
                        "state": "ACTIVE",
                        "selected_transport": {"protocol": "webrtc", "version": "1.0"},
                        "capabilities": {
                            "protocol_version": "1.0",
                            "tracks": [{"name": "output", "kind": "video", "direction": "recvonly"}]
                        }
                    }"#,
                );
            }
            if req.method == Method::Post && req.url.ends_with("/connections") {
                return json(r#"{"connection_id": 1}"#);
            }
            if req.method == Method::Post && req.url.ends_with("/sdp_params") {
                return Ok(HttpResponse {
                    status: 200,
                    headers: vec![],
                    body: vec![],
                });
            }
            if req.method == Method::Get && req.url.ends_with("/sdp_params") {
                // The race: the teardown runs to completion — closing the peer
                // transport — before finish_transport ever sees the answer.
                let reactor = self
                    .reactor
                    .lock()
                    .unwrap()
                    .clone()
                    .and_then(|w| w.upgrade());
                if let Some(reactor) = reactor {
                    reactor
                        .handle_peer_event(PeerEvent::ConnectionStateChanged(
                            PeerConnectionState::Failed,
                        ))
                        .await;
                }
                return json(r#"{"sdp_answer": "answer"}"#);
            }
            Err(CoreError::Http(format!(
                "TeardownRacingHttp: no route for {:?} {}",
                req.method, req.url
            )))
        }
    }

    /// Fails the test if `finish_transport` calls into it after the transport is
    /// already known to be torn down — the exact call the bug report says hits
    /// the wasm transport's own "not prepared" guard.
    struct PanicsIfSetRemoteDescriptionIsCalled;

    #[async_trait::async_trait]
    impl PeerTransport for PanicsIfSetRemoteDescriptionIsCalled {
        async fn prepare(
            &self,
            _: &[IceServer],
            _: &[TrackCapability],
        ) -> Result<PreparedOffer, CoreError> {
            Ok(PreparedOffer {
                sdp_offer: "offer".into(),
                track_mapping: vec![],
            })
        }
        async fn set_remote_description(&self, _: &str) -> Result<(), CoreError> {
            panic!(
                "finish_transport must not call into a transport it already knows \
                 a concurrent teardown closed"
            );
        }
        fn send_data(&self, _: &[u8], _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_control(&self, _: &[u8]) -> Result<(), CoreError> {
            Ok(())
        }
        async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        async fn close(&self) -> Result<(), CoreError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn finish_transport_surfaces_the_real_reason_when_a_teardown_races_ahead_of_set_remote_description(
    ) {
        let http = Arc::new(TeardownRacingHttp::new());
        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: http.clone() as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: Arc::new(PanicsIfSetRemoteDescriptionIsCalled) as SharedPeer,
            },
            ReactorOptions::new("http://localhost", "test-model"),
        ));
        http.arm(&reactor);

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            reactor.connect(ConnectOptions::default()),
        )
        .await
        .expect("connect() must not hang waiting on a transport that already closed");

        match result {
            Err(CoreError::Disconnected(message)) => {
                assert!(
                    message.contains("Failed"),
                    "expected the real teardown reason, got: {message}"
                );
            }
            other => panic!(
                "expected the real disconnect reason instead of a generic error, got {other:?}"
            ),
        }
    }

    /// The narrower half of the same race (flagged in review on this PR): the
    /// teardown doesn't finish before `set_remote_description` is called — it
    /// lands *during* that call, so the call itself fails (the way the real
    /// wasm transport's own "not prepared" guard would) rather than being
    /// skipped by the pre-check above. The failure still has to map back to the
    /// real recorded reason, not the transport's generic one.
    struct TeardownDuringSetRemoteDescriptionPeer {
        reactor: std::sync::Mutex<Option<std::sync::Weak<Reactor>>>,
    }

    impl TeardownDuringSetRemoteDescriptionPeer {
        fn new() -> Self {
            Self {
                reactor: std::sync::Mutex::new(None),
            }
        }

        fn arm(&self, reactor: &Arc<Reactor>) {
            *self.reactor.lock().unwrap() = Some(Arc::downgrade(reactor));
        }
    }

    #[async_trait::async_trait]
    impl PeerTransport for TeardownDuringSetRemoteDescriptionPeer {
        async fn prepare(
            &self,
            _: &[IceServer],
            _: &[TrackCapability],
        ) -> Result<PreparedOffer, CoreError> {
            Ok(PreparedOffer {
                sdp_offer: "offer".into(),
                track_mapping: vec![],
            })
        }
        async fn set_remote_description(&self, _: &str) -> Result<(), CoreError> {
            let reactor = self
                .reactor
                .lock()
                .unwrap()
                .clone()
                .and_then(|w| w.upgrade());
            if let Some(reactor) = reactor {
                reactor
                    .handle_peer_event(PeerEvent::ConnectionStateChanged(
                        PeerConnectionState::Failed,
                    ))
                    .await;
            }
            // What a transport whose state the teardown just wiped underneath
            // this call would raise.
            Err(CoreError::InvalidState(
                "peer transport not prepared".into(),
            ))
        }
        fn send_data(&self, _: &[u8], _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_control(&self, _: &[u8]) -> Result<(), CoreError> {
            Ok(())
        }
        async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        async fn close(&self) -> Result<(), CoreError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_teardown_that_lands_during_set_remote_description_still_surfaces_the_real_reason() {
        // Unarmed: the HTTP side plays out with no race of its own, so the only
        // teardown is the one the peer transport below triggers mid-call.
        let http = Arc::new(TeardownRacingHttp::new());
        let peer = Arc::new(TeardownDuringSetRemoteDescriptionPeer::new());
        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: http as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: peer.clone() as SharedPeer,
            },
            ReactorOptions::new("http://localhost", "test-model"),
        ));
        peer.arm(&reactor);

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            reactor.connect(ConnectOptions::default()),
        )
        .await
        .expect("connect() must not hang");

        match result {
            Err(CoreError::Disconnected(message)) => {
                assert!(
                    message.contains("Failed"),
                    "expected the real teardown reason, got: {message}"
                );
            }
            other => panic!(
                "expected the real disconnect reason instead of the transport's generic \
                 error, got {other:?}"
            ),
        }
    }

    /// The third window in the same race (flagged in a second round of review
    /// on this PR): the teardown lands *after* `set_remote_description`
    /// succeeds but before the readiness gate resolves. `teardown()` drops
    /// `ready_gate`, so the gate receiver resolves to the cancelled branch —
    /// which has to map back to the real recorded reason too, not `Aborted`.
    struct TeardownAfterSetRemoteDescriptionPeer {
        reactor: std::sync::Mutex<Option<std::sync::Weak<Reactor>>>,
    }

    impl TeardownAfterSetRemoteDescriptionPeer {
        fn new() -> Self {
            Self {
                reactor: std::sync::Mutex::new(None),
            }
        }

        fn arm(&self, reactor: &Arc<Reactor>) {
            *self.reactor.lock().unwrap() = Some(Arc::downgrade(reactor));
        }
    }

    #[async_trait::async_trait]
    impl PeerTransport for TeardownAfterSetRemoteDescriptionPeer {
        async fn prepare(
            &self,
            _: &[IceServer],
            _: &[TrackCapability],
        ) -> Result<PreparedOffer, CoreError> {
            Ok(PreparedOffer {
                sdp_offer: "offer".into(),
                track_mapping: vec![],
            })
        }
        async fn set_remote_description(&self, _: &str) -> Result<(), CoreError> {
            // Succeeds, but the teardown this triggers drops `ready_gate`
            // before readiness ever arrives — nothing in this test signals
            // `DataChannelOpen`/`ControlChannelOpen`/`Connected`.
            let reactor = self
                .reactor
                .lock()
                .unwrap()
                .clone()
                .and_then(|w| w.upgrade());
            if let Some(reactor) = reactor {
                reactor
                    .handle_peer_event(PeerEvent::ConnectionStateChanged(
                        PeerConnectionState::Failed,
                    ))
                    .await;
            }
            Ok(())
        }
        fn send_data(&self, _: &[u8], _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_control(&self, _: &[u8]) -> Result<(), CoreError> {
            Ok(())
        }
        async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        async fn close(&self) -> Result<(), CoreError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_teardown_that_lands_while_awaiting_readiness_still_surfaces_the_real_reason() {
        let http = Arc::new(TeardownRacingHttp::new());
        let peer = Arc::new(TeardownAfterSetRemoteDescriptionPeer::new());
        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: http as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: peer.clone() as SharedPeer,
            },
            ReactorOptions::new("http://localhost", "test-model"),
        ));
        peer.arm(&reactor);

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            reactor.connect(ConnectOptions::default()),
        )
        .await
        .expect("connect() must not hang");

        match result {
            Err(CoreError::Disconnected(message)) => {
                assert!(
                    message.contains("Failed"),
                    "expected the real teardown reason, got: {message}"
                );
            }
            other => {
                panic!("expected the real disconnect reason instead of Aborted, got {other:?}")
            }
        }
    }

    /// The flip side of the same race (flagged in a third round of review on
    /// this PR): an *intentional* concurrent `disconnect()` also sets
    /// `closing` and drops `ready_gate`, but — unlike a peer-driven teardown —
    /// never records a `teardown_reason`. That must still surface as
    /// `Aborted`, not get misreported as `Disconnected`.
    struct DisconnectsDuringSetRemoteDescriptionPeer {
        reactor: std::sync::Mutex<Option<std::sync::Weak<Reactor>>>,
    }

    impl DisconnectsDuringSetRemoteDescriptionPeer {
        fn new() -> Self {
            Self {
                reactor: std::sync::Mutex::new(None),
            }
        }

        fn arm(&self, reactor: &Arc<Reactor>) {
            *self.reactor.lock().unwrap() = Some(Arc::downgrade(reactor));
        }
    }

    #[async_trait::async_trait]
    impl PeerTransport for DisconnectsDuringSetRemoteDescriptionPeer {
        async fn prepare(
            &self,
            _: &[IceServer],
            _: &[TrackCapability],
        ) -> Result<PreparedOffer, CoreError> {
            Ok(PreparedOffer {
                sdp_offer: "offer".into(),
                track_mapping: vec![],
            })
        }
        async fn set_remote_description(&self, _: &str) -> Result<(), CoreError> {
            // Succeeds, but the caller-initiated disconnect this triggers
            // drops `ready_gate` before readiness ever arrives — nothing in
            // this test signals `DataChannelOpen`/`ControlChannelOpen`/
            // `Connected`. Unlike the peer-failure tests above, this never
            // goes through `on_peer_connection_state`, so `teardown_reason`
            // stays unset.
            let reactor = self
                .reactor
                .lock()
                .unwrap()
                .clone()
                .and_then(|w| w.upgrade());
            if let Some(reactor) = reactor {
                let _ = reactor.disconnect(false).await;
            }
            Ok(())
        }
        fn send_data(&self, _: &[u8], _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_control(&self, _: &[u8]) -> Result<(), CoreError> {
            Ok(())
        }
        async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        async fn close(&self) -> Result<(), CoreError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_intentional_concurrent_disconnect_still_surfaces_aborted() {
        let http = Arc::new(TeardownRacingHttp::new());
        let peer = Arc::new(DisconnectsDuringSetRemoteDescriptionPeer::new());
        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: http as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: peer.clone() as SharedPeer,
            },
            ReactorOptions::new("http://localhost", "test-model"),
        ));
        peer.arm(&reactor);

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            reactor.connect(ConnectOptions::default()),
        )
        .await
        .expect("connect() must not hang");

        match result {
            Err(CoreError::Aborted) => {}
            other => panic!("expected Aborted for a caller-cancelled connect, got {other:?}"),
        }
    }

    // ── get_stats() ────────────────────────────────────────────────────────────

    /// Refused before the engine is asked. A transport with no peer connection
    /// answers a report of zeroes, which cannot be told from a live connection
    /// carrying nothing — so the state is checked here, where it is known.
    #[tokio::test]
    async fn get_stats_is_refused_unless_the_session_is_ready() {
        let reactor = make_reactor();

        let result = reactor.get_stats().await;

        match result {
            Err(CoreError::InvalidState(message)) => {
                // The status is named, so a caller polling too early can see why.
                assert!(message.contains("disconnected"), "message was: {message}");
            }
            other => panic!("expected InvalidState, got {other:?}"),
        }
    }

    /// `NullPeer` does not override `get_stats`, so this exercises the trait's
    /// default — which refuses, rather than answering an empty report a caller
    /// would read as a healthy idle connection.
    #[tokio::test]
    async fn a_transport_that_reports_no_statistics_refuses_rather_than_answering_nothing() {
        let reactor = make_reactor();
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;

        let result = reactor.get_stats().await;

        assert!(matches!(result, Err(CoreError::Peer(_))), "got {result:?}");
    }

    /// The whole point of the sampler living on the client: the second call is a
    /// rate because the first one left a baseline behind.
    #[tokio::test]
    async fn successive_calls_derive_a_rate_from_the_previous_sample() {
        struct CountingPeer {
            bytes: std::sync::atomic::AtomicU64,
        }

        #[async_trait::async_trait]
        impl PeerTransport for CountingPeer {
            async fn prepare(
                &self,
                _: &[IceServer],
                _: &[TrackCapability],
            ) -> Result<PreparedOffer, CoreError> {
                Ok(PreparedOffer {
                    sdp_offer: String::new(),
                    track_mapping: vec![],
                })
            }
            async fn set_remote_description(&self, _: &str) -> Result<(), CoreError> {
                Ok(())
            }
            fn send_data(&self, _: &[u8], _: bool) -> Result<(), CoreError> {
                Ok(())
            }
            fn send_control(&self, _: &[u8]) -> Result<(), CoreError> {
                Ok(())
            }
            async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
                Ok(())
            }
            async fn get_stats(&self) -> Result<crate::peer::TransportStats, CoreError> {
                // A thousand more bytes on every call.
                let bytes = self
                    .bytes
                    .fetch_add(1_000, std::sync::atomic::Ordering::SeqCst)
                    + 1_000;
                Ok(crate::peer::TransportStats {
                    inbound: vec![crate::peer::InboundRtpStats {
                        ssrc: 7,
                        bytes_received: bytes,
                        packets_received: 10,
                        ..crate::peer::InboundRtpStats::default()
                    }],
                    // The rate is measured on the pair ICE nominated, so there
                    // has to be one: a report with streams and no nominated pair
                    // is what a connection looks like before ICE has chosen a
                    // path, and has no rate to give.
                    candidate_pairs: vec![crate::peer::CandidatePairStats {
                        priority: 9,
                        state: crate::peer::CandidatePairState::Succeeded,
                        nominated: true,
                        bytes_received: bytes,
                        ..crate::peer::CandidatePairStats::default()
                    }],
                    ..crate::peer::TransportStats::default()
                })
            }
            async fn close(&self) -> Result<(), CoreError> {
                Ok(())
            }
        }

        // `TestPlatform`'s clock is frozen at zero, and a rate needs a window.
        // A second's worth per call, so the arithmetic below is exact rather than
        // dependent on how long the test took.
        struct TickingClock {
            ms: std::sync::atomic::AtomicU64,
        }

        impl Platform for TickingClock {
            fn sleep(&self, d: Duration) -> BoxFut<'static, ()> {
                Box::pin(tokio::time::sleep(d))
            }
            fn now_ms(&self) -> f64 {
                self.ms
                    .fetch_add(1_000, std::sync::atomic::Ordering::SeqCst) as f64
            }
        }

        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: Arc::new(PendingHttp) as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TickingClock {
                    ms: std::sync::atomic::AtomicU64::new(0),
                }) as SharedPlatform,
                peer: Arc::new(CountingPeer {
                    bytes: std::sync::atomic::AtomicU64::new(0),
                }) as SharedPeer,
            },
            ReactorOptions::new("http://localhost", "test-model"),
        ));
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;

        let first = reactor.get_stats().await.expect("first sample");
        assert_eq!(first.bytes_received, 1_000);
        // Nothing to difference against yet, and a zero here would read as an
        // idle connection.
        assert_eq!(first.incoming_bitrate_bps, None);

        let second = reactor.get_stats().await.expect("second sample");
        assert_eq!(second.bytes_received, 2_000);
        // 1000 bytes over the 1000 ms the clock advanced.
        assert_eq!(second.incoming_bitrate_bps, Some(8_000.0));
    }

    /// The baseline belongs to the peer connection that produced it. Reading a
    /// rate across a disconnect would average over a window in which nothing was
    /// connected.
    #[tokio::test]
    async fn a_disconnect_drops_the_stats_baseline() {
        let reactor = make_reactor();
        // Seed a baseline the way a sample would, then tear the transport down.
        reactor
            .stats
            .sample(&crate::peer::TransportStats::default(), 1_000.0);

        reactor.teardown(true, false).await;

        let after = reactor
            .stats
            .sample(&crate::peer::TransportStats::default(), 2_000.0);
        assert_eq!(after.incoming_bitrate_bps, None);
    }

    // ── disconnect() / reconnect() session lifecycle ────────────────────────────

    /// A plain disconnect() ends the session server-side when this client created
    /// it — not recoverable, unlike reconnect()'s internal teardown.
    #[tokio::test]
    async fn disconnect_terminates_a_session_this_client_created() {
        let http = Arc::new(RecordingHttp::default());
        let reactor = make_reactor_with_http(http.clone());
        {
            let mut state = reactor.state.lock().unwrap();
            state.session_id = Some("s1".to_string());
            state.created_session = true;
        }

        reactor.disconnect(false).await.unwrap();

        assert_eq!(http.delete_count(), 1);
    }

    /// An adopted session (connect(session_id=...)) is the creator's to
    /// terminate, not this client's — disconnect() must not attempt to.
    #[tokio::test]
    async fn disconnect_does_not_terminate_an_adopted_session() {
        let http = Arc::new(RecordingHttp::default());
        let reactor = make_reactor_with_http(http.clone());
        {
            let mut state = reactor.state.lock().unwrap();
            state.session_id = Some("s1".to_string());
            state.created_session = false;
        }

        reactor.disconnect(false).await.unwrap();

        assert_eq!(http.delete_count(), 0);
    }

    /// reconnect() from `ready` tears down the live connection first — but must
    /// not end the session server-side in the process, or there would be nothing
    /// left to reconnect to.
    #[tokio::test]
    async fn reconnect_from_ready_does_not_terminate_the_session() {
        let http = Arc::new(RecordingHttp::default());
        let reactor = make_reactor_with_http(http.clone());
        {
            let mut state = reactor.state.lock().unwrap();
            state.session_id = Some("s1".to_string());
            state.created_session = true;
            state.status = ReactorStatus::Ready;
        }

        // establish_transport can't actually succeed against RecordingHttp (no ICE
        // servers route) — irrelevant here, the assertion is about what happened
        // before that, not whether the reconnect attempt itself completes. It does
        // have to actually be reached, though: the old "reject while ready" guard
        // would also leave delete_count() at 0, for the wrong reason.
        let _ = reactor.reconnect(None).await;

        assert_eq!(http.delete_count(), 0);
        assert!(
            http.saw_any_request(),
            "reconnect() must tear down and proceed past `ready`, not reject outright"
        );
    }

    /// reconnect() with no session at all — never connected, or a previous
    /// disconnect() already ended it — has nothing to reconnect to.
    #[tokio::test]
    async fn reconnect_without_a_session_errors() {
        let reactor = make_reactor();
        let result = reactor.reconnect(None).await;
        assert!(matches!(result, Err(CoreError::InvalidState(_))));
    }

    /// A caller can override the SDP-poll attempt limit for a specific
    /// reconnect, same as `ConnectOptions::max_sdp_attempts` does for connect.
    #[tokio::test]
    async fn reconnect_overrides_sdp_max_attempts() {
        let http = Arc::new(RecordingHttp::default());
        let reactor = make_reactor_with_http(http.clone());
        {
            let mut state = reactor.state.lock().unwrap();
            state.session_id = Some("s1".to_string());
            state.created_session = false;
        }

        // RecordingHttp has no ICE-servers route, so the reconnect fails
        // immediately — after the override was taken, which is what matters.
        let _ = reactor.reconnect(Some(3)).await;

        assert_eq!(reactor.state.lock().unwrap().sdp_max_attempts, 3);
    }

    // ── Heartbeat ─────────────────────────────────────────────────────────────

    /// run_heartbeat() exits after one interval when status is Disconnected.
    #[tokio::test]
    async fn heartbeat_exits_when_disconnected() {
        let reactor = make_reactor_heartbeat(Duration::from_millis(20));

        let completed =
            tokio::time::timeout(Duration::from_millis(300), reactor.run_heartbeat()).await;

        assert!(
            completed.is_ok(),
            "heartbeat should exit within one interval when not Ready"
        );
    }

    /// A stale heartbeat exits when the epoch advances (new connect/reconnect).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn heartbeat_exits_when_epoch_changes() {
        let reactor = make_reactor_heartbeat(Duration::from_millis(40));

        // Force Ready so the heartbeat would otherwise keep looping.
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;

        let r = reactor.clone();
        let hb = tokio::spawn(async move { r.run_heartbeat().await });

        // Give the heartbeat a moment to start its first sleep.
        tokio::time::sleep(Duration::from_millis(5)).await;

        // Bump epoch — simulates a new connect() or reconnect().
        {
            let mut s = reactor.state.lock().unwrap();
            s.heartbeat_epoch = s.heartbeat_epoch.wrapping_add(1);
        }

        // Heartbeat wakes up after ~40 ms, sees the epoch mismatch, and exits.
        let result = tokio::time::timeout(Duration::from_millis(300), hb).await;
        assert!(result.is_ok(), "heartbeat should stop after epoch change");
    }

    // ── client_stats ──────────────────────────────────────────────────

    /// `client_stats` is fire-and-forget, exactly like `ping`: no request id,
    /// `Notification` kind, and the batch crosses whole rather than one
    /// message per reading.
    #[test]
    fn client_stats_sends_the_batch_as_a_single_notification() {
        use std::collections::HashMap;

        use crate::protocol::wire::v1::control::ControlClientMessage;
        use crate::protocol::wire::v1::platform::{
            client_track_stat, FrameStage, TrackDirection, TrackKind, VideoCodec,
        };

        let peer = Arc::new(RecordingPeer::default());
        let reactor = make_reactor_with_peer(peer.clone());
        let stat = ClientTrackStat {
            timestamp: 1_700_000_000_000,
            track_name: "main_video".to_string(),
            kind: TrackKind::Video as i32,
            direction: TrackDirection::Recvonly as i32,
            codec: Some(client_track_stat::Codec::VideoCodec(VideoCodec::Vp9 as i32)),
            paused: false,
            metrics: HashMap::from([("bitrate_bps".to_string(), 950_000.0)]),
            frame_stages: vec![FrameStage {
                name: "decode".to_string(),
                total_ms: 120.0,
                frames: 150,
                part_of: String::new(),
            }],
            ..ClientTrackStat::default()
        };
        let connection_stat = ClientConnectionStat {
            timestamp: 1_700_000_000_000,
            metrics: HashMap::from([("time_to_connect_ms".to_string(), 850.0)]),
            ..ClientConnectionStat::default()
        };

        reactor
            .client_stats(vec![stat.clone()], Some(connection_stat.clone()))
            .unwrap();

        let sent = peer.sent_control.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let message = ControlClientMessage::decode(sent[0].as_slice()).unwrap();
        assert_eq!(message.request_id, "");
        assert_eq!(message.kind, MessageKind::Notification as i32);
        match message.payload {
            Some(ClientPayload::ClientStats(stats)) => {
                assert_eq!(stats.track_stats, vec![stat]);
                assert_eq!(stats.connection_stat, Some(connection_stat));
            }
            other => panic!("expected a ClientStats payload, got {other:?}"),
        }
    }

    // ── run_client_stats ──────────────────────────────────────────────

    /// A peer whose engine reports one received video stream on mid `"0"`, and
    /// records every control message sent through it.
    #[derive(Default)]
    struct StatsPeer {
        sent_control: Mutex<Vec<Vec<u8>>>,
        /// Report no streams and no candidate pair, as a connection with no
        /// media measured yet does.
        no_readings: bool,
        /// Readings taken, which the data channel's chunking totals grow with:
        /// two messages sent per reading, each 1 ms in the queue.
        readings: std::sync::atomic::AtomicU64,
    }

    #[async_trait::async_trait]
    impl PeerTransport for StatsPeer {
        async fn prepare(
            &self,
            _: &[IceServer],
            _: &[TrackCapability],
        ) -> Result<PreparedOffer, CoreError> {
            Ok(PreparedOffer {
                sdp_offer: String::new(),
                track_mapping: vec![],
            })
        }
        async fn set_remote_description(&self, _: &str) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_data(&self, _: &[u8], _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_control(&self, payload: &[u8]) -> Result<(), CoreError> {
            self.sent_control.lock().unwrap().push(payload.to_vec());
            Ok(())
        }
        async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        async fn get_stats(&self) -> Result<crate::peer::TransportStats, CoreError> {
            if self.no_readings {
                return Ok(crate::peer::TransportStats::default());
            }
            Ok(crate::peer::TransportStats {
                inbound: vec![crate::peer::InboundRtpStats {
                    ssrc: 7,
                    kind: crate::peer::StreamKind::Video,
                    mid: Some("0".to_string()),
                    codec_mime_type: Some("video/VP8".to_string()),
                    packets_received: 10,
                    ..crate::peer::InboundRtpStats::default()
                }],
                // On a mid only a test that maps a sent track reports.
                outbound: vec![crate::peer::OutboundRtpStats {
                    ssrc: 8,
                    kind: crate::peer::StreamKind::Video,
                    mid: Some("1".to_string()),
                    codec_mime_type: Some("video/VP8".to_string()),
                    packets_sent: 10,
                    ..crate::peer::OutboundRtpStats::default()
                }],
                candidate_pairs: vec![crate::peer::CandidatePairStats {
                    current_round_trip_time_s: 0.02,
                    state: crate::peer::CandidatePairState::Succeeded,
                    nominated: true,
                    ..crate::peer::CandidatePairStats::default()
                }],
                data_chunking: {
                    let n = self
                        .readings
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        + 1;
                    Some(crate::peer::ChunkingTotals {
                        messages_sent: 2 * n,
                        queue_wait_s: 0.002 * n as f64,
                        first_native_s: 0.001 * n as f64,
                        native_send_s: 0.001 * n as f64,
                        ..crate::peer::ChunkingTotals::default()
                    })
                },
            })
        }
        async fn close(&self) -> Result<(), CoreError> {
            Ok(())
        }
    }

    fn make_reactor_with_stats_peer(peer: Arc<StatsPeer>, interval: Duration) -> Arc<Reactor> {
        let mut options = ReactorOptions::new("http://localhost", "test-model");
        options.client_stats_interval = interval;
        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: Arc::new(PendingHttp) as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: peer as SharedPeer,
            },
            options,
        ));
        {
            let mut state = reactor.state.lock().unwrap();
            state.status = ReactorStatus::Ready;
            state.track_mapping = vec![TrackMappingEntry {
                name: "main_video".to_string(),
                kind: crate::protocol::session::TrackKind::Video,
                direction: crate::protocol::session::TrackDirection::Recvonly,
                mid: "0".to_string(),
            }];
            state.time_to_connect_ms = Some(812.345_6);
        }
        reactor
    }

    fn sent_client_stats(peer: &StatsPeer) -> Vec<ClientStats> {
        use crate::protocol::wire::v1::control::ControlClientMessage;

        peer.sent_control
            .lock()
            .unwrap()
            .iter()
            .filter_map(
                |bytes| match ControlClientMessage::decode(bytes.as_slice()) {
                    Ok(message) => match message.payload {
                        Some(ClientPayload::ClientStats(stats)) => Some(stats),
                        _ => None,
                    },
                    Err(_) => None,
                },
            )
            .collect()
    }

    /// A batch every interval, each with the track's reading and the
    /// connection's — and the time to connect on the first one only, since it is
    /// a fact about the connection rather than a reading that moves.
    #[tokio::test]
    async fn client_stats_report_every_interval_with_the_connect_time_once() {
        let peer = Arc::new(StatsPeer::default());
        let reactor = make_reactor_with_stats_peer(peer.clone(), Duration::from_millis(20));

        let r = reactor.clone();
        let task = tokio::spawn(async move { r.run_client_stats().await });
        tokio::time::sleep(Duration::from_millis(110)).await;
        // A new connection ends this one's reporter.
        reactor.state.lock().unwrap().heartbeat_epoch += 1;
        tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("the reporter exits when the epoch changes")
            .unwrap();

        let batches = sent_client_stats(&peer);
        assert!(batches.len() >= 2, "got {} batch(es)", batches.len());
        for (i, batch) in batches.iter().enumerate() {
            assert_eq!(batch.track_stats.len(), 1);
            assert_eq!(batch.track_stats[0].track_name, "main_video");
            let metrics = &batch.connection_stat.as_ref().unwrap().metrics;
            assert_eq!(metrics.get("connection_rtt_ms"), Some(&20.0));
            let expected = (i == 0).then_some(&812.346);
            assert_eq!(metrics.get("time_to_connect_ms"), expected, "batch {i}");
        }
    }

    /// A frame the SDK timed before the reporter task first ran belongs to this
    /// connection, so it goes out in the first batch.
    #[tokio::test]
    async fn stage_times_from_before_the_reporter_ran_reach_the_first_batch() {
        let peer = Arc::new(StatsPeer::default());
        let reactor = make_reactor_with_stats_peer(peer.clone(), Duration::from_millis(20));
        reactor
            .stage_times
            .add("main_video", crate::stage_times::DELIVERY, 1.5);

        let r = reactor.clone();
        let task = tokio::spawn(async move { r.run_client_stats().await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        reactor.state.lock().unwrap().heartbeat_epoch += 1;
        tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("the reporter exits when the epoch changes")
            .unwrap();

        let first = &sent_client_stats(&peer)[0].track_stats[0];
        let delivery = first
            .frame_stages
            .iter()
            .find(|s| s.name == crate::stage_times::DELIVERY)
            .expect("the delivery timed before the reporter ran");
        assert_eq!(delivery.frames, 1);
    }

    /// Run the reporter for a few intervals, until the epoch moves on.
    async fn report_briefly(reactor: &Arc<Reactor>) {
        let r = reactor.clone();
        let task = tokio::spawn(async move { r.run_client_stats().await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        reactor.state.lock().unwrap().heartbeat_epoch += 1;
        tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("the reporter exits when the epoch changes")
            .unwrap();
    }

    fn stage_on<'a>(batch: &'a ClientStats, track: &str, stage: &str) -> Option<&'a FrameStage> {
        batch
            .track_stats
            .iter()
            .find(|s| s.track_name == track)?
            .frame_stages
            .iter()
            .find(|s| s.name == stage)
    }

    /// A pushed frame's hand-off is timed on the track it was pushed to and
    /// goes out with that track's reading.
    #[tokio::test]
    async fn a_pushed_frame_reports_submit_on_its_track() {
        let peer = Arc::new(StatsPeer::default());
        let reactor = make_reactor_with_stats_peer(peer.clone(), Duration::from_millis(20));
        reactor
            .state
            .lock()
            .unwrap()
            .track_mapping
            .push(TrackMappingEntry {
                name: "webcam".to_string(),
                kind: crate::protocol::session::TrackKind::Video,
                direction: crate::protocol::session::TrackDirection::Sendonly,
                mid: "1".to_string(),
            });

        reactor.push_video_frame("webcam", &[0; 16], 2, 2);
        reactor.push_video_frame("webcam", &[0; 16], 2, 2);
        report_briefly(&reactor).await;

        let first = &sent_client_stats(&peer)[0];
        let submit = stage_on(first, "webcam", crate::stage_times::SUBMIT)
            .expect("submit on the pushed track");
        assert_eq!(submit.frames, 2);
        assert!(stage_on(first, "main_video", crate::stage_times::SUBMIT).is_none());
    }

    /// The time the host binding spent on a frame before handing it over
    /// counts toward its submit stage.
    #[test]
    fn a_timed_push_counts_the_bindings_time_toward_submit() {
        let reactor = make_reactor();
        let generation = reactor.push_begin();
        reactor.push_video_frame_timed("webcam", &[0; 16], 2, 2, &[], None, 3.5, generation);
        reactor.push_video_frame_timed("webcam", &[0; 16], 2, 2, &[], None, f64::NAN, generation);

        let stages = reactor.stage_times.take_from(generation).unwrap();
        let submit = &stages["webcam"][0];
        assert_eq!(submit.frames, 2);
        // `TestPlatform`'s clock is frozen, so the binding's time is all of it.
        assert!((submit.total_ms - 3.5).abs() < 1e-9);
    }

    /// A reconnect that lands while the binding is still working on a frame
    /// leaves that frame with the old connection.
    #[test]
    fn a_reconnect_during_the_bindings_work_keeps_the_frame_out_of_the_new_connection() {
        let reactor = make_reactor();
        let generation = reactor.push_begin();
        // The binding copies the frame; meanwhile the next connection begins.
        reactor.stage_times.begin_connection();
        reactor.push_video_frame_timed("webcam", &[0; 16], 2, 2, &[], None, 3.5, generation);

        let current = reactor.push_begin();
        assert!(reactor.stage_times.take_from(current).unwrap().is_empty());
    }

    /// A push bound to a connection a newer one replaced is refused, and one
    /// of the current connection goes through.
    #[test]
    fn a_push_of_a_connection_that_ended_is_refused() {
        let reactor = make_reactor();
        let first = reactor.push_begin();
        reactor.begin_connection();
        let second = reactor.push_begin();

        assert!(!reactor.push_video_frame_of(first, "webcam", &[0; 16], 2, 2, &[], 1));
        assert!(reactor.push_video_frame_of(second, "webcam", &[0; 16], 2, 2, &[], 2));
        let stages = reactor.stage_times.take_from(second).unwrap();
        assert_eq!(stages["webcam"][0].frames, 1);
    }

    /// A frame timed before `reconnect()` belongs to the old connection, and
    /// stays out of the new one's first batch.
    #[tokio::test]
    async fn a_time_from_before_a_reconnect_stays_out_of_the_new_connection() {
        let peer = Arc::new(StatsPeer::default());
        let reactor = make_reactor_with_stats_peer(peer.clone(), Duration::from_millis(20));
        reactor.state.lock().unwrap().session_id = Some("session".to_string());
        reactor
            .stage_times
            .add("main_video", crate::stage_times::DELIVERY, 1.5);

        // The new connection begins before its transport is up; the fake
        // HTTP never answers, so stop there.
        let r = reactor.clone();
        let reconnecting = tokio::spawn(async move { r.reconnect(None).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        reconnecting.abort();
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;
        report_briefly(&reactor).await;

        let batches = sent_client_stats(&peer);
        assert!(!batches.is_empty());
        assert!(stage_on(&batches[0], "main_video", crate::stage_times::DELIVERY).is_none());
    }

    /// A frame timed before the engine reports its track's stream waits for
    /// the first batch that has a reading for that track.
    #[tokio::test]
    async fn stages_of_a_track_with_no_reading_yet_wait_for_one() {
        let peer = Arc::new(StatsPeer::default());
        let reactor = make_reactor_with_stats_peer(peer.clone(), Duration::from_millis(20));
        reactor
            .stage_times
            .add("webcam", crate::stage_times::SUBMIT, 2.0);

        // No reading for "webcam" yet: its mid is not mapped.
        let r = reactor.clone();
        let task = tokio::spawn(async move { r.run_client_stats().await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        reactor
            .state
            .lock()
            .unwrap()
            .track_mapping
            .push(TrackMappingEntry {
                name: "webcam".to_string(),
                kind: crate::protocol::session::TrackKind::Video,
                direction: crate::protocol::session::TrackDirection::Sendonly,
                mid: "1".to_string(),
            });
        tokio::time::sleep(Duration::from_millis(50)).await;
        reactor.state.lock().unwrap().heartbeat_epoch += 1;
        tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("the reporter exits when the epoch changes")
            .unwrap();

        let submits: Vec<u64> = sent_client_stats(&peer)
            .iter()
            .filter_map(|b| stage_on(b, "webcam", crate::stage_times::SUBMIT))
            .map(|s| s.frames)
            .collect();
        assert_eq!(submits, [1], "sent once, with the first webcam reading");
    }

    /// With nothing measured, one batch still goes out, for the environment;
    /// after that, an empty interval sends nothing.
    #[tokio::test]
    async fn the_environment_goes_out_once_with_nothing_measured() {
        let peer = Arc::new(StatsPeer {
            no_readings: true,
            ..StatsPeer::default()
        });
        let reactor = make_reactor_with_stats_peer(peer.clone(), Duration::from_millis(10));
        reactor.state.lock().unwrap().time_to_connect_ms = None;

        report_briefly(&reactor).await;

        let batches = sent_client_stats(&peer);
        assert_eq!(batches.len(), 1, "got {} batch(es)", batches.len());
        assert!(batches[0].track_stats.is_empty());
        let connection = batches[0].connection_stat.as_ref().unwrap();
        assert!(connection.metrics.is_empty());
        assert!(connection.environment.is_some());
    }

    /// Nothing goes out before an interval has passed, and nothing at all once
    /// the session is no longer ready.
    #[tokio::test]
    async fn client_stats_wait_an_interval_and_stop_when_not_ready() {
        let peer = Arc::new(StatsPeer::default());
        let reactor = make_reactor_with_stats_peer(peer.clone(), Duration::from_millis(50));

        let r = reactor.clone();
        let task = tokio::spawn(async move { r.run_client_stats().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(sent_client_stats(&peer).is_empty());

        reactor.state.lock().unwrap().status = ReactorStatus::Disconnected;
        tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("the reporter exits when not ready")
            .unwrap();
        assert!(sent_client_stats(&peer).is_empty());
    }

    #[tokio::test]
    async fn a_zero_client_stats_interval_disables_the_reporter() {
        let peer = Arc::new(StatsPeer::default());
        let reactor = make_reactor_with_stats_peer(peer.clone(), Duration::ZERO);

        tokio::time::timeout(Duration::from_millis(100), reactor.run_client_stats())
            .await
            .expect("returns at once");
        assert!(sent_client_stats(&peer).is_empty());
    }

    /// Measured from the start of `connect()`/`reconnect()` to `Ready`.
    #[test]
    fn reaching_ready_measures_the_time_to_connect() {
        let reactor = make_reactor();
        {
            let mut state = reactor.state.lock().unwrap();
            state.status = ReactorStatus::Waiting;
            // `TestPlatform`'s clock is frozen at zero.
            state.connect_started_ms = Some(-1_250.0);
        }

        reactor.set_status(ReactorStatus::Ready);

        assert_eq!(
            reactor.state.lock().unwrap().time_to_connect_ms,
            Some(1_250.0)
        );
    }

    // ── send_command ─────────────────────────────────────────────────

    use crate::protocol::wire::struct_convert::value_to_struct;
    use crate::protocol::wire::v1::common::MessageKind;
    use crate::protocol::wire::v1::data::DataServerMessage;
    use crate::protocol::wire::v1::model::ModelMessage;
    use prost::Message as _;

    fn encode_data_response(request_id: &str, payload: data_server_message::Payload) -> Vec<u8> {
        DataServerMessage {
            request_id: request_id.to_string(),
            kind: MessageKind::Response as i32,
            payload: Some(payload),
        }
        .encode_to_vec()
    }

    /// send_command() resolves once the correlated reply arrives —
    /// the DataCorrelator's first-ever request_id is deterministic ("data_1")
    /// on a freshly constructed Reactor, so the test can address it directly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_command_resolves_the_correlated_reply() {
        let reactor = make_reactor();
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;

        let r = reactor.clone();
        let call = tokio::spawn(async move { r.send_command("get_state", json!({}), None).await });

        // Give the call a moment to register with the DataCorrelator.
        tokio::time::sleep(Duration::from_millis(5)).await;

        let bytes = encode_data_response(
            "data_1",
            data_server_message::Payload::Message(ModelMessage {
                r#type: "get_state_reply".into(),
                data: value_to_struct(json!({"brightness": 1.0})),
            }),
        );
        reactor.on_data_message(&bytes);

        let result = tokio::time::timeout(Duration::from_millis(300), call)
            .await
            .expect("send_command should resolve")
            .unwrap()
            .unwrap();
        assert_eq!(
            result,
            Some(json!({"type": "get_state_reply", "data": {"brightness": 1.0}}))
        );
    }

    /// A caller that stops awaiting `send_command()` after its reply resolved
    /// the request, but before it took the reply's arrival, leaves none behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_command_dropped_after_its_reply_resolved_keeps_no_arrival() {
        let reactor = make_reactor();
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;

        let mut call = Box::pin(reactor.send_command("get_state", json!({}), None));
        // Polled once: the command is sent and awaits its reply.
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(call.as_mut(), &mut cx).is_pending());

        let bytes = encode_data_response(
            "data_1",
            data_server_message::Payload::Message(ModelMessage {
                r#type: "get_state_reply".into(),
                data: None,
            }),
        );
        reactor.on_data_message(&bytes);
        drop(call);

        assert!(reactor.data.take_arrival("data_1").is_none());
    }

    /// A bodyless ack (a handler that returned no message) resolves
    /// `send_command()` to `Ok(None)` instead of hanging until the timeout.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_command_resolves_a_bodyless_ack_to_none() {
        let reactor = make_reactor();
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;

        let r = reactor.clone();
        let call = tokio::spawn(async move { r.send_command("set_paused", json!({}), None).await });

        tokio::time::sleep(Duration::from_millis(5)).await;

        let bytes = DataServerMessage {
            request_id: "data_1".to_string(),
            kind: MessageKind::Response as i32,
            payload: None,
        }
        .encode_to_vec();
        reactor.on_data_message(&bytes);

        let result = tokio::time::timeout(Duration::from_millis(300), call)
            .await
            .expect("send_command should resolve")
            .unwrap()
            .unwrap();
        assert_eq!(result, None);
    }

    /// A correlated reply carrying a message resolves the awaiting call *and*
    /// is dispatched as a `message` event, so a listener sees it alongside the
    /// resolved call. Only a correlated *error* is withheld from the event
    /// surface (see `send_command_surfaces_a_correlated_error`). Downstream
    /// guidance turns on this, so it is pinned rather than left implicit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_correlated_reply_also_dispatches_a_message_event() {
        let reactor = make_reactor();
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;
        let mut events = reactor.subscribe();

        let r = reactor.clone();
        let call = tokio::spawn(async move { r.send_command("set_prompt", json!({}), None).await });
        tokio::time::sleep(Duration::from_millis(5)).await;

        let bytes = encode_data_response(
            "data_1",
            data_server_message::Payload::Message(crate::protocol::wire::v1::model::ModelMessage {
                r#type: "prompt_accepted".into(),
                data: None,
            }),
        );
        reactor.on_data_message(&bytes);

        let resolved = tokio::time::timeout(Duration::from_millis(300), call)
            .await
            .expect("send_command should resolve")
            .unwrap()
            .unwrap();
        assert_eq!(
            resolved.as_ref().and_then(|v| v["type"].as_str()),
            Some("prompt_accepted"),
            "the awaiting call receives the reply"
        );

        let event = tokio::time::timeout(Duration::from_millis(100), events.next())
            .await
            .expect("a message event should be dispatched for a correlated reply")
            .expect("event stream stayed open");
        match event {
            ReactorEvent::Message(value) => {
                assert_eq!(value["type"].as_str(), Some("prompt_accepted"));
            }
            other => panic!("expected a Message event, got {other:?}"),
        }
    }

    /// A correlated `Error` reply surfaces as `CoreError::CommandRequest`,
    /// not just a generic error event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_command_surfaces_a_correlated_error() {
        let reactor = make_reactor();
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;

        let r = reactor.clone();
        let call =
            tokio::spawn(async move { r.send_command("bad_command", json!({}), None).await });

        tokio::time::sleep(Duration::from_millis(5)).await;

        let bytes = encode_data_response(
            "data_1",
            data_server_message::Payload::Error(crate::protocol::wire::v1::common::Error {
                code: "BAD_COMMAND".into(),
                message: "unknown command".into(),
                track: None,
                stream_id: None,
            }),
        );
        reactor.on_data_message(&bytes);

        let result = tokio::time::timeout(Duration::from_millis(300), call)
            .await
            .expect("send_command should resolve")
            .unwrap();
        match result {
            Err(CoreError::CommandRequest {
                command,
                code,
                message,
            }) => {
                assert_eq!(command, "bad_command");
                assert_eq!(code, "BAD_COMMAND");
                assert_eq!(message, "unknown command");
            }
            other => panic!("expected CommandRequest error, got {other:?}"),
        }
        // A correlated error must not *also* fire as a global error — the
        // caller already has it via the awaited Result.
        assert!(
            reactor.last_error().is_none(),
            "correlated error should not also surface as a global error"
        );
    }

    /// An *uncorrelated* error (empty/unknown request_id — e.g. arriving
    /// after a timeout already cancelled the correlation) has no awaiting
    /// caller to deliver it to, so it must still surface as a global error.
    #[test]
    fn uncorrelated_error_still_surfaces_globally() {
        let reactor = make_reactor();

        let bytes = encode_data_response(
            "",
            data_server_message::Payload::Error(crate::protocol::wire::v1::common::Error {
                code: "BAD_COMMAND".into(),
                message: "unknown command".into(),
                track: None,
                stream_id: None,
            }),
        );
        reactor.on_data_message(&bytes);

        let error = reactor
            .last_error()
            .expect("uncorrelated error should surface globally");
        assert_eq!(error.details.code, "BAD_COMMAND");
    }

    /// A refused stream reaches the event with the track and the stream it
    /// names, and is not worth retrying: the same stream is refused again.
    #[test]
    fn a_refused_stream_surfaces_with_its_track_and_stream() {
        let reactor = make_reactor();

        reactor.on_data_message(&encode_data_response(
            "",
            data_server_message::Payload::Error(crate::protocol::wire::v1::common::Error {
                code: codes::STREAM_REFUSED.into(),
                message: "a fifth stream on the track".into(),
                track: Some("mic".into()),
                stream_id: Some("stream-5".into()),
            }),
        ));

        let error = reactor.last_error().expect("the refusal surfaces");
        assert_eq!(error.details.code, codes::STREAM_REFUSED);
        assert_eq!(error.details.track.as_deref(), Some("mic"));
        assert_eq!(error.details.stream_id.as_deref(), Some("stream-5"));
        assert!(!error.details.recoverable);
    }

    /// A timeout cancels the pending correlation so a late reply is not
    /// delivered to a dropped receiver.
    #[tokio::test]
    async fn send_command_times_out() {
        let mut opts = ReactorOptions::new("http://localhost", "test-model");
        opts.control_request_timeout = Duration::from_millis(20);
        let reactor = make_reactor_opts(opts);
        reactor.state.lock().unwrap().status = ReactorStatus::Ready;

        let result = reactor.send_command("get_state", json!({}), None).await;
        assert!(matches!(result, Err(CoreError::Timeout(_))));
    }

    // ── Uploads ─────────────────────────────────────────────────────────────

    /// An empty file is rejected before any network call — the previous
    /// (aiortc-based) SDK validated this in Python; this restores the check at
    /// the layer every FFI upload entry point (path- and bytes-based) shares,
    /// rather than duplicating it per binding. `PendingHttp` backs this reactor
    /// and never resolves, so a request escaping past the check would hang the
    /// test rather than fail it cleanly.
    #[tokio::test]
    async fn upload_file_rejects_an_empty_file() {
        let reactor = make_reactor();
        {
            let mut state = reactor.state.lock().unwrap();
            state.session_id = Some("sess-1".into());
            state.status = ReactorStatus::Ready;
        }

        let result = tokio::time::timeout(
            Duration::from_millis(200),
            reactor.upload_file("f.bin", "application/octet-stream", vec![]),
        )
        .await
        .expect("should reject the empty file without touching the network");

        assert!(matches!(result, Err(CoreError::InvalidState(msg)) if msg.contains("empty")));
    }

    /// Without a session, `upload_file()` fails on that before ever looking at
    /// the bytes.
    #[tokio::test]
    async fn upload_file_requires_a_ready_session() {
        let reactor = make_reactor();

        let result = reactor
            .upload_file("f.bin", "application/octet-stream", vec![1, 2, 3])
            .await;

        assert!(matches!(result, Err(CoreError::InvalidState(msg)) if msg.contains("ready")));
    }
    // ── Session info + per-connect options ─────────────────────────────────────

    /// Plays a connect as far as the ready session, then stops answering: the
    /// ICE-servers request never resolves, so the connect neither completes nor
    /// tears down and the state it built up stays readable.
    struct ScriptedHttp;

    #[async_trait::async_trait]
    impl HttpClient for ScriptedHttp {
        async fn request(&self, req: HttpRequest) -> Result<HttpResponse, CoreError> {
            let json = |body: &str| {
                Ok(HttpResponse {
                    status: 200,
                    headers: vec![],
                    body: body.as_bytes().to_vec(),
                })
            };
            if req.url.ends_with("/ice_servers") {
                std::future::pending::<()>().await;
                unreachable!()
            }
            if req.method == Method::Post && req.url.ends_with("/sessions") {
                return json(r#"{"session_id": "sess_1", "state": "CREATED"}"#);
            }
            if req.method == Method::Get && req.url.ends_with("/sessions/sess_1") {
                return json(
                    r#"{
                        "session_id": "sess_1",
                        "state": "ACTIVE",
                        "cluster": "test-cluster",
                        "selected_transport": {"protocol": "webrtc", "version": "1.0"},
                        "capabilities": {
                            "protocol_version": "1.0",
                            "tracks": [{"name": "output", "kind": "video", "direction": "recvonly"}]
                        }
                    }"#,
                );
            }
            Err(CoreError::Http(format!(
                "ScriptedHttp: no route for {}",
                req.url
            )))
        }
    }

    /// A binding that wants the session's cluster, model or server version has
    /// the whole resource `connect()` already fetched, rather than having to
    /// re-request it.
    #[tokio::test]
    async fn the_session_resource_is_readable_once_capabilities_arrive() {
        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: Arc::new(ScriptedHttp) as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: Arc::new(NullPeer) as SharedPeer,
            },
            ReactorOptions::new("http://localhost", "test-model"),
        ));
        let mut events = reactor.subscribe();

        let r = reactor.clone();
        let connecting = tokio::spawn(async move { r.connect(ConnectOptions::default()).await });

        // Wait for the capabilities event: the same moment the session resource
        // is recorded, and before the connect stalls on ICE servers.
        tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(event) = events.next().await {
                if matches!(event, ReactorEvent::CapabilitiesReceived(_)) {
                    return;
                }
            }
            panic!("capabilities were never published");
        })
        .await
        .expect("capabilities should arrive");

        let session = reactor.session_info().expect("session resource recorded");
        assert_eq!(session.session_id, "sess_1");
        assert_eq!(session.cluster.as_deref(), Some("test-cluster"));

        connecting.abort();
    }

    // ── preset_tracks fast path ─────────────────────────────────────────────

    /// Like `ScriptedHttp`, but `/ice_servers` resolves immediately (empty
    /// list) so the `preset_tracks` path's concurrent `peer.prepare()` can
    /// actually complete, and `/connections` never resolves so a connect that
    /// reaches registration parks there instead of completing or erroring.
    struct PresetTracksHttp {
        real_tracks_json: &'static str,
        requests: std::sync::Mutex<Vec<(Method, String)>>,
    }

    impl PresetTracksHttp {
        fn new(real_tracks_json: &'static str) -> Self {
            Self {
                real_tracks_json,
                requests: Default::default(),
            }
        }

        fn saw(&self, method: Method, url_suffix: &str) -> bool {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .any(|(m, u)| *m == method && u.ends_with(url_suffix))
        }
    }

    #[async_trait::async_trait]
    impl HttpClient for PresetTracksHttp {
        async fn request(&self, req: HttpRequest) -> Result<HttpResponse, CoreError> {
            self.requests
                .lock()
                .unwrap()
                .push((req.method, req.url.clone()));
            let json = |body: String| {
                Ok(HttpResponse {
                    status: 200,
                    headers: vec![],
                    body: body.into_bytes(),
                })
            };
            if req.url.ends_with("/ice_servers") {
                return json(r#"{"ice_servers": []}"#.to_string());
            }
            if req.method == Method::Post && req.url.ends_with("/sessions") {
                return json(r#"{"session_id": "sess_1", "state": "CREATED"}"#.to_string());
            }
            if req.method == Method::Get && req.url.ends_with("/sessions/sess_1") {
                return json(format!(
                    r#"{{
                        "session_id": "sess_1",
                        "state": "ACTIVE",
                        "selected_transport": {{"protocol": "webrtc", "version": "1.0"}},
                        "capabilities": {{"protocol_version": "1.0", "tracks": {}}}
                    }}"#,
                    self.real_tracks_json
                ));
            }
            if req.method == Method::Post && req.url.ends_with("/connections") {
                std::future::pending::<()>().await;
                unreachable!()
            }
            Err(CoreError::Http(format!(
                "PresetTracksHttp: no route for {:?} {}",
                req.method, req.url
            )))
        }
    }

    /// Records what it was asked to prepare, and whether it was later closed
    /// without ever being sent.
    #[derive(Default)]
    struct SpyPeer {
        prepared_tracks: std::sync::Mutex<Option<Vec<TrackCapability>>>,
        closed: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl PeerTransport for SpyPeer {
        async fn prepare(
            &self,
            _: &[IceServer],
            tracks: &[TrackCapability],
        ) -> Result<PreparedOffer, CoreError> {
            *self.prepared_tracks.lock().unwrap() = Some(tracks.to_vec());
            Ok(PreparedOffer {
                sdp_offer: "offer".into(),
                track_mapping: vec![],
            })
        }
        async fn set_remote_description(&self, _: &str) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_data(&self, _: &[u8], _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        fn send_control(&self, _: &[u8]) -> Result<(), CoreError> {
            Ok(())
        }
        async fn set_track_direction(&self, _: &str, _: bool) -> Result<(), CoreError> {
            Ok(())
        }
        async fn close(&self) -> Result<(), CoreError> {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    fn output_track(name: &str) -> TrackCapability {
        TrackCapability {
            name: name.into(),
            kind: crate::protocol::session::TrackKind::Video,
            direction: TrackDirection::Recvonly,
            streams: false,
        }
    }

    /// A duplicate name in the preset must not let it stand in for a real
    /// track it doesn't actually name — `[a, a]` is not `[a, b]`, even though
    /// naive "every preset item is present in the real list" logic would
    /// think so (both `a`s independently find a match, `b` goes unchecked).
    #[test]
    fn tracks_match_rejects_a_duplicate_preset_standing_in_for_a_missing_track() {
        let preset = vec![output_track("a"), output_track("a")];
        let real = vec![output_track("a"), output_track("b")];
        assert!(!tracks_match(&preset, &real));
        assert!(!tracks_match(&real, &preset));
    }

    /// A preset names the model's tracks; whether the runtime takes streams on
    /// them is not part of that, so a preset written without it still matches.
    #[test]
    fn tracks_match_ignores_whether_a_track_takes_streams() {
        let input = |streams| TrackCapability {
            name: "mic".into(),
            kind: crate::protocol::session::TrackKind::Audio,
            direction: TrackDirection::Sendonly,
            streams,
        };
        assert!(tracks_match(&[input(false)], &[input(true)]));
        assert!(tracks_match(&[input(true)], &[input(false)]));
    }

    #[test]
    fn tracks_match_accepts_a_genuine_duplicate_on_both_sides() {
        let a = vec![output_track("a"), output_track("a")];
        let b = vec![output_track("a"), output_track("a")];
        assert!(tracks_match(&a, &b));
    }

    /// A preset that disagrees with the coordinator's real tracks fails fast,
    /// with the never-sent offer discarded, instead of registering a
    /// connection for tracks the caller didn't ask for.
    #[tokio::test]
    async fn preset_tracks_mismatch_fails_fast_without_registering_a_connection() {
        let http = Arc::new(PresetTracksHttp::new(
            r#"[{"name": "output", "kind": "video", "direction": "recvonly"}]"#,
        ));
        let peer = Arc::new(SpyPeer::default());
        let mut opts = ReactorOptions::new("http://localhost", "test-model");
        opts.preset_tracks = Some(vec![output_track("wrong")]);
        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: http.clone() as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: peer.clone() as SharedPeer,
            },
            opts,
        ));

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            reactor.connect(ConnectOptions::default()),
        )
        .await
        .expect("a mismatch should fail fast rather than hang");

        assert!(matches!(
            result,
            Err(CoreError::PresetTracksMismatch { .. })
        ));
        assert!(
            peer.closed.load(std::sync::atomic::Ordering::SeqCst),
            "the never-sent offer's peer connection should be closed"
        );
        assert!(
            !http.saw(Method::Post, "/connections"),
            "a mismatched preset must never reach connection registration"
        );
    }

    /// A preset that agrees with the coordinator's real tracks (regardless of
    /// list order) proceeds straight to registration using the offer already
    /// built concurrently with the session-ready poll.
    #[tokio::test]
    async fn preset_tracks_matching_reality_proceeds_with_the_concurrently_built_offer() {
        let http = Arc::new(PresetTracksHttp::new(
            r#"[{"name": "b", "kind": "audio", "direction": "sendonly"},
                {"name": "a", "kind": "video", "direction": "recvonly"}]"#,
        ));
        let peer = Arc::new(SpyPeer::default());
        let mut opts = ReactorOptions::new("http://localhost", "test-model");
        // Same tracks, deliberately listed in the other order.
        opts.preset_tracks = Some(vec![
            output_track("a"),
            TrackCapability {
                name: "b".into(),
                kind: crate::protocol::session::TrackKind::Audio,
                direction: TrackDirection::Sendonly,
                streams: false,
            },
        ]);
        let reactor = Arc::new(Reactor::new(
            ReactorDeps {
                http: http.clone() as SharedHttp,
                auth: Arc::new(NoAuth) as SharedAuth,
                platform: Arc::new(TestPlatform) as SharedPlatform,
                peer: peer.clone() as SharedPeer,
            },
            opts,
        ));

        let r = reactor.clone();
        let connecting = tokio::spawn(async move { r.connect(ConnectOptions::default()).await });

        tokio::time::timeout(Duration::from_secs(1), async {
            while !http.saw(Method::Post, "/connections") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a matching preset should reach connection registration");

        assert_eq!(
            peer.prepared_tracks.lock().unwrap().as_ref().map(Vec::len),
            Some(2)
        );

        connecting.abort();
    }

    /// Disconnecting ends the session, so what it looked like is no longer the
    /// answer to "what session are we on".
    #[tokio::test]
    async fn the_session_resource_is_cleared_on_disconnect() {
        let reactor = make_reactor();
        {
            let mut state = reactor.state.lock().unwrap();
            state.session_id = Some("sess_1".into());
            state.session_info = Some(SessionResponse {
                session_id: "sess_1".into(),
                state: crate::protocol::session::SessionState::Active,
                model: None,
                cluster: None,
                server_info: None,
                selected_transport: None,
                capabilities: None,
                ended: None,
                extra: Default::default(),
            });
        }

        reactor.disconnect(false).await.unwrap();

        assert!(reactor.session_info().is_none());
    }

    /// The JS SDK takes both of these per connect, so a client cannot be asked
    /// to decide them once at construction.
    #[tokio::test]
    async fn connect_options_override_the_client_defaults() {
        let http = Arc::new(RecordingHttp::default());
        let reactor = make_reactor_with_http(http.clone());
        assert!(reactor.state.lock().unwrap().auto_resume_tracks);

        // RecordingHttp has no route for session creation, so the connect fails
        // immediately — after the overrides were taken, which is what matters.
        let _ = reactor
            .connect(ConnectOptions {
                auto_resume_tracks: Some(false),
                max_sdp_attempts: Some(3),
                ..Default::default()
            })
            .await;

        let state = reactor.state.lock().unwrap();
        assert!(!state.auto_resume_tracks);
        assert_eq!(state.sdp_max_attempts, 3);
    }

    /// A client that connected with its output tracks left paused must not have
    /// them resumed behind its back by the next connect or reconnect, so an
    /// override sticks until another one replaces it.
    #[tokio::test]
    async fn a_connect_option_sticks_until_it_is_overridden_again() {
        let http = Arc::new(RecordingHttp::default());
        let reactor = make_reactor_with_http(http.clone());

        let _ = reactor
            .connect(ConnectOptions {
                auto_resume_tracks: Some(false),
                ..Default::default()
            })
            .await;
        let _ = reactor.connect(ConnectOptions::default()).await;

        assert!(!reactor.state.lock().unwrap().auto_resume_tracks);

        let _ = reactor
            .connect(ConnectOptions {
                auto_resume_tracks: Some(true),
                ..Default::default()
            })
            .await;

        assert!(reactor.state.lock().unwrap().auto_resume_tracks);
    }

    #[test]
    fn the_sdks_stages_join_their_tracks_reading_in_trip_order() {
        use crate::protocol::wire::v1::platform::{FrameStage, TrackDirection};
        use crate::stage_times::DELIVERY;

        let stage = |name: &str, frames: u64| FrameStage {
            name: name.to_string(),
            total_ms: 1.0,
            frames,
            part_of: String::new(),
        };
        let mut stats = vec![ClientTrackStat {
            track_name: "main_video".to_string(),
            direction: TrackDirection::Recvonly as i32,
            frame_stages: vec![stage("jitter_buffer", 150), stage("decode", 150)],
            ..ClientTrackStat::default()
        }];
        let sdk = HashMap::from([
            ("main_video".to_string(), vec![stage(DELIVERY, 149)]),
            ("gone".to_string(), vec![stage(DELIVERY, 1)]),
        ]);

        add_sdk_stages(&mut stats, sdk);

        let names: Vec<&str> = stats[0]
            .frame_stages
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["jitter_buffer", "decode", DELIVERY]);
    }

    mod stepped;
    mod streams;
}

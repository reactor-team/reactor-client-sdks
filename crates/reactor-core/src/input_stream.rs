//! Streams: runs of frames to one input track of the model, each with a start
//! and an end, sent on the data channel as fast as the client has them — one
//! reply of speech, say, which a talking-avatar model renders as it arrives.
//!
//! A stream travels as `PushFrames` whose `TrackFrames` carry its
//! `stream_id`, and ends with one that sets `stream_end`. The runtime takes
//! streams on every input track its session descriptor marks with
//! `"streams": true` (reactor-runtime 3.13.0 or later), in streamed and
//! stepped sessions alike; in a stepped session a stream's frames keep their
//! place among the steps sent around them.
//!
//! Experimental: may change in a minor release.

use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::error::CoreError;
use crate::protocol::session::TrackKind;
use crate::protocol::wire::v1::platform::TrackKind as WireTrackKind;
use crate::protocol::wire::v1::step::{Frame, TrackFrames};
use crate::reactor::Reactor;
use crate::step::{push_frames_message, raw_audio_frame, raw_video_frame, PixelLayout};

/// The sample rates a stream's audio may have, in samples per second.
pub const STREAM_AUDIO_RATES: RangeInclusive<u32> = 8_000..=192_000;

/// The channel counts a stream's audio may have.
pub const STREAM_AUDIO_CHANNELS: RangeInclusive<u32> = 1..=8;

/// How much a `PushFrames` can grow past its size with no samples once
/// samples are added: each of its five nested lengths and the frame's sample
/// count is a varint that grows by at most 4 bytes below 4 GiB.
const AUDIO_MESSAGE_GROWTH: usize = 6 * 4;

/// A stream on one input track, from [`Reactor::open_stream`].
///
/// The first write starts the stream, and its format (an audio stream's
/// rate and channels) holds for every later write. [`InputStream::end`]
/// ends it. Writes go out at once, each as one `PushFrames`, or as several
/// when audio is larger than one data-channel message; nothing is buffered.
///
/// A write that fails sends nothing and leaves the stream as it was, except
/// where a failure ends it: the runtime refusing the stream
/// (`stream_refused`, every later call returns [`CoreError::StreamRefused`]),
/// or its connection closing (the runtime ends a client's streams when it
/// disconnects, so after a reconnect every write returns `INVALID_STATE`).
///
/// Dropping a handle whose stream sent frames and has not ended ends it, so
/// a forgotten handle does not hold one of the track's four stream slots
/// until the connection closes.
///
/// Calls from several threads are taken one at a time, in the order they
/// take the stream. Experimental: may change in a minor release.
pub struct InputStream {
    reactor: Weak<Reactor>,
    registry: Arc<StreamRegistry>,
    id: String,
    track: String,
    kind: TrackKind,
    /// The connection the stream belongs to ([`Reactor::push_begin`]).
    connection: u64,
    state: Arc<Mutex<StreamState>>,
}

#[derive(Debug, Default)]
pub(crate) struct StreamState {
    /// An audio stream's rate and channels, set by its first write.
    audio_format: Option<(u32, u32)>,
    /// Whether a write sent frames, so the runtime knows the stream.
    started: bool,
    ended: Option<Ended>,
    refused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// By [`InputStream::end`].
    ByEnd,
    /// By its connection closing, which ends it on the runtime too.
    ByConnection,
}

/// What [`Reactor::send_stream`] did with a stream's messages.
pub(crate) enum StreamSend {
    Sent,
    /// The stream's connection was replaced by a newer one; nothing was sent.
    ConnectionGone,
    /// The channel refused message number `sent`, or the session is not
    /// ready; the messages before it went out.
    Failed {
        sent: usize,
        error: CoreError,
    },
}

/// The streams opened on one client, so a refusal from the runtime, which
/// names a stream by its id, reaches the handle of that stream.
#[derive(Debug, Default)]
pub(crate) struct StreamRegistry {
    opened: AtomicU64,
    open: Mutex<HashMap<String, Weak<Mutex<StreamState>>>>,
}

impl StreamRegistry {
    /// A new stream's id, unique among this client's streams, and its state.
    fn open(&self) -> (String, Arc<Mutex<StreamState>>) {
        let id = format!("stream-{}", self.opened.fetch_add(1, Ordering::Relaxed) + 1);
        let state = Arc::new(Mutex::new(StreamState::default()));
        self.open
            .lock()
            .unwrap()
            .insert(id.clone(), Arc::downgrade(&state));
        (id, state)
    }

    /// Mark the stream `id` refused, when this client still has it open.
    pub(crate) fn refuse(&self, id: &str) {
        // Taken out first: a write holds its stream's state while it sends,
        // and takes this map to forget the stream.
        let state = self.open.lock().unwrap().get(id).and_then(Weak::upgrade);
        if let Some(state) = state {
            state.lock().unwrap().refused = true;
        }
    }

    fn forget(&self, id: &str) {
        self.open.lock().unwrap().remove(id);
    }
}

impl InputStream {
    pub(crate) fn open(
        reactor: &Arc<Reactor>,
        registry: &Arc<StreamRegistry>,
        track: &str,
        kind: TrackKind,
        connection: u64,
    ) -> Self {
        let (id, state) = registry.open();
        Self {
            reactor: Arc::downgrade(reactor),
            registry: registry.clone(),
            id,
            track: track.to_string(),
            kind,
            connection,
            state,
        }
    }

    /// The stream's id, as the wire and the runtime's refusals name it, and
    /// as the model reads it in each frame's metadata.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The input track the stream feeds.
    pub fn track_name(&self) -> &str {
        &self.track
    }

    /// Send interleaved PCM: `samples` holds `num_channels` interleaved
    /// channels at `sample_rate`. The runtime mixes it to mono, resamples it
    /// to the track's rate and cuts it into 10 ms frames for the model.
    ///
    /// Fails, sending nothing, with `INVALID_STATE` when the track is a
    /// video track, the rate is outside [`STREAM_AUDIO_RATES`], the channel
    /// count outside [`STREAM_AUDIO_CHANNELS`], `samples` is empty or does
    /// not divide into the channels, or the rate and channels differ from
    /// the stream's first write. `MESSAGE_TOO_LARGE` when the data channel's
    /// message limit cannot hold even one sample.
    pub fn write_audio(
        &self,
        samples: &[i16],
        sample_rate: u32,
        num_channels: u32,
    ) -> Result<(), CoreError> {
        let mut state = self.state.lock().unwrap();
        self.check_open(&mut state)?;
        self.check_kind(TrackKind::Audio)?;
        if !STREAM_AUDIO_RATES.contains(&sample_rate) {
            return Err(self.invalid(format!(
                "a sample rate of {sample_rate} Hz is outside {}..={} Hz",
                STREAM_AUDIO_RATES.start(),
                STREAM_AUDIO_RATES.end()
            )));
        }
        if !STREAM_AUDIO_CHANNELS.contains(&num_channels) {
            return Err(self.invalid(format!(
                "{num_channels} channels is outside {}..={}",
                STREAM_AUDIO_CHANNELS.start(),
                STREAM_AUDIO_CHANNELS.end()
            )));
        }
        if samples.is_empty() || !samples.len().is_multiple_of(num_channels as usize) {
            return Err(self.invalid(format!(
                "{} samples do not make whole frames of {num_channels} channels",
                samples.len()
            )));
        }
        if let Some((rate, channels)) = state.audio_format {
            if (rate, channels) != (sample_rate, num_channels) {
                return Err(self.invalid(format!(
                    "the stream started at {rate} Hz and {channels} channels, \
                     and a write cannot change that"
                )));
            }
        }
        let reactor = self.reactor()?;
        let payloads = self.audio_messages(
            samples,
            sample_rate,
            num_channels,
            reactor.max_message_bytes(),
        )?;
        self.send(&reactor, &mut state, &payloads)?;
        state.audio_format = Some((sample_rate, num_channels));
        Ok(())
    }

    /// Send one picture: `pixels` in `layout`, `width` by `height`, stamped
    /// with `capture_time_us` when given. The model reads it as RGB, with
    /// the stream's metadata in place of any of its own.
    ///
    /// Fails, sending nothing, with `INVALID_STATE` when the track is an
    /// audio track or `pixels` is not a `width` by `height` picture in
    /// `layout`, and `MESSAGE_TOO_LARGE` when the picture does not fit in
    /// one data-channel message: a picture cannot be split.
    pub fn write_video(
        &self,
        pixels: &[u8],
        width: u32,
        height: u32,
        layout: PixelLayout,
        capture_time_us: Option<i64>,
    ) -> Result<(), CoreError> {
        let mut state = self.state.lock().unwrap();
        self.check_open(&mut state)?;
        self.check_kind(TrackKind::Video)?;
        let frame = (width > 0 && height > 0)
            .then(|| raw_video_frame(pixels, width, height, layout, None, capture_time_us))
            .flatten()
            .ok_or_else(|| {
                self.invalid(format!(
                    "{} bytes are not a {width}x{height} picture of {} bytes per pixel",
                    pixels.len(),
                    layout.bytes_per_pixel()
                ))
            })?;
        let reactor = self.reactor()?;
        let payload = self.message(vec![frame], 0.0, false);
        let max = reactor.max_message_bytes();
        if payload.len() > max {
            return Err(CoreError::MessageTooLarge {
                size: payload.len(),
                max,
            });
        }
        self.send(&reactor, &mut state, &[payload])
    }

    /// End the stream: the model reads its end frame after its last one.
    ///
    /// A stream that sent nothing ends without a message, and one that has
    /// ended, by this call or by its connection closing, returns `Ok` and
    /// sends nothing. A refused stream returns [`CoreError::StreamRefused`].
    /// When the end cannot be sent (the session is not ready, or the channel
    /// refused it) the stream stays open and the error is returned.
    pub fn end(&self) -> Result<(), CoreError> {
        let mut state = self.state.lock().unwrap();
        if state.refused {
            return Err(self.refused());
        }
        if state.ended.is_some() {
            return Ok(());
        }
        if !state.started {
            self.close(&mut state, Ended::ByEnd);
            return Ok(());
        }
        let Some(reactor) = self.reactor.upgrade() else {
            self.close(&mut state, Ended::ByConnection);
            return Ok(());
        };
        let rate = state.audio_format.map_or(0.0, |(rate, _)| f64::from(rate));
        match reactor.send_stream(self.connection, &[self.message(vec![], rate, true)]) {
            StreamSend::Sent => {
                self.close(&mut state, Ended::ByEnd);
                Ok(())
            }
            StreamSend::ConnectionGone => {
                self.close(&mut state, Ended::ByConnection);
                Ok(())
            }
            StreamSend::Failed { error, .. } => Err(error),
        }
    }

    /// The reactor, while the client lives.
    fn reactor(&self) -> Result<Arc<Reactor>, CoreError> {
        self.reactor
            .upgrade()
            .ok_or_else(|| CoreError::Disconnected("the client was destroyed".into()))
    }

    /// Refuse a call on a stream that has ended or was refused. A stream
    /// whose connection was replaced has ended with it.
    fn check_open(&self, state: &mut StreamState) -> Result<(), CoreError> {
        if state.refused {
            return Err(self.refused());
        }
        if state.ended.is_none() {
            let replaced = self
                .reactor
                .upgrade()
                .is_some_and(|reactor| reactor.push_begin() != self.connection);
            if replaced {
                self.close(state, Ended::ByConnection);
            }
        }
        match state.ended {
            None => Ok(()),
            Some(Ended::ByEnd) => Err(self.invalid("the stream has ended".into())),
            Some(Ended::ByConnection) => {
                Err(self.invalid("the stream ended when its connection closed".into()))
            }
        }
    }

    fn check_kind(&self, kind: TrackKind) -> Result<(), CoreError> {
        if self.kind == kind {
            return Ok(());
        }
        let (track, write) = match self.kind {
            TrackKind::Audio => ("an audio", "video"),
            TrackKind::Video => ("a video", "audio"),
        };
        Err(self.invalid(format!(
            "'{}' is {track} track, and takes no {write}",
            self.track
        )))
    }

    fn send(
        &self,
        reactor: &Reactor,
        state: &mut StreamState,
        payloads: &[Vec<u8>],
    ) -> Result<(), CoreError> {
        match reactor.send_stream(self.connection, payloads) {
            StreamSend::Sent => {
                state.started = true;
                Ok(())
            }
            StreamSend::ConnectionGone => {
                self.close(state, Ended::ByConnection);
                Err(self.invalid("the stream ended when its connection closed".into()))
            }
            StreamSend::Failed { sent, error } => {
                state.started |= sent > 0;
                Err(error)
            }
        }
    }

    fn close(&self, state: &mut StreamState, how: Ended) {
        state.ended = Some(how);
        self.registry.forget(&self.id);
    }

    /// `samples` as `PushFrames` that each fit in `max` bytes, cut on whole
    /// frames of `num_channels` samples.
    fn audio_messages(
        &self,
        samples: &[i16],
        sample_rate: u32,
        num_channels: u32,
        max: usize,
    ) -> Result<Vec<Vec<u8>>, CoreError> {
        let channels = num_channels as usize;
        let rate = f64::from(sample_rate);
        let frame = |chunk: &[i16]| {
            raw_audio_frame(chunk, num_channels).expect("a chunk of whole frames of the channels")
        };
        let empty = self.message(vec![frame(&[])], rate, false).len();
        let bytes_per_frame = channels * 2;
        let per_message = max.saturating_sub(empty + AUDIO_MESSAGE_GROWTH) / bytes_per_frame;
        if per_message == 0 {
            return Err(CoreError::MessageTooLarge {
                size: empty + AUDIO_MESSAGE_GROWTH + bytes_per_frame,
                max,
            });
        }
        let payloads: Vec<Vec<u8>> = samples
            .chunks(per_message * channels)
            .map(|chunk| self.message(vec![frame(chunk)], rate, false))
            .collect();
        if let Some(over) = payloads.iter().find(|payload| payload.len() > max) {
            return Err(CoreError::MessageTooLarge {
                size: over.len(),
                max,
            });
        }
        Ok(payloads)
    }

    /// One `PushFrames` of this stream, encoded.
    fn message(&self, frames: Vec<Frame>, rate: f64, end: bool) -> Vec<u8> {
        let kind = match self.kind {
            TrackKind::Audio => WireTrackKind::Audio,
            TrackKind::Video => WireTrackKind::Video,
        };
        prost::Message::encode_to_vec(&push_frames_message(vec![TrackFrames {
            track: self.track.clone(),
            kind: kind as i32,
            frames,
            rate,
            stream_id: Some(self.id.clone()),
            stream_end: end,
        }]))
    }

    fn invalid(&self, why: String) -> CoreError {
        CoreError::InvalidState(format!("stream '{}' on '{}': {why}", self.id, self.track))
    }

    fn refused(&self) -> CoreError {
        CoreError::StreamRefused {
            track: self.track.clone(),
            stream_id: self.id.clone(),
        }
    }
}

impl Drop for InputStream {
    fn drop(&mut self) {
        // Best effort: an end that cannot be sent leaves the stream to end
        // with its connection.
        let _ = self.end();
        self.registry.forget(&self.id);
    }
}

impl std::fmt::Debug for InputStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputStream")
            .field("id", &self.id)
            .field("track", &self.track)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

//! Helpers shared by the Reactor C libraries.
//!
//! An internal crate: it is linked into each C library and is never
//! published on its own. It exports no C symbols of its own. Every
//! `#[no_mangle]` entry point stays in the library that declares it in its
//! header; what lives here is the machinery behind those entry points.
//!
//! Because this is an `rlib`, each C library that links it carries its own
//! copy, statics included. Its state is per linked library, not per process:
//! two Reactor C libraries in one process each have their own async runtime,
//! worker pool, logger setup and tracked tasks.
//!
//! * [`callbacks`] — the boundary where a library calls back into the host:
//!   [`CallbackGate`](callbacks::CallbackGate) and the
//!   [`HostThread`](callbacks::HostThread)s that callbacks run on.
//! * [`http`] — [`ReqwestHttpClient`](http::ReqwestHttpClient), the core's HTTP
//!   client.
//! * [`peer`] — [`ReactorWebRtcPeerTransport`](peer::ReactorWebRtcPeerTransport),
//!   the core's WebRTC transport over libwebrtc, and [`audio_input`], the
//!   pushed PCM it sends.
//! * [`runtime`] — each linked C library's async runtime, the logger it
//!   starts, and the background tasks a handle owns.
//! * [`error`] — errors handed back through an out-parameter or a completion.
//! * [`strings`] — C strings in and out.
//! * [`platform`] — process setup a platform needs before any of the above.

pub mod audio_input;
pub mod callbacks;
pub mod error;
pub mod http;
pub mod peer;
pub mod platform;
pub mod runtime;
pub mod strings;

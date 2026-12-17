//! Streams' C ABI: a [`ReactorInputStream`] from [`reactor_open_stream`],
//! written with [`reactor_input_stream_write_audio`] and
//! [`reactor_input_stream_write_video`], ended with
//! [`reactor_input_stream_end`], and released with
//! [`reactor_input_stream_free`]. Experimental: may change in a minor release.
//!
//! Every call is synchronous: a write hands its frames to the data channel
//! and returns. A call that fails returns, or stores in `error_out`, a heap
//! JSON error object of the shape every completion reports, which the caller
//! frees with [`reactor_free_string`](crate::reactor_free_string).

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};

use reactor_core::error::CoreError;
use reactor_core::input_stream::InputStream;
use reactor_core::step::PixelLayout;

use crate::{error_details_ptr, ReactorHandle};

/// A stream on one input track. See [`InputStream`].
pub struct ReactorInputStream {
    stream: InputStream,
    id: CString,
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidState(message.to_string())
}

/// Open a stream on the input track `track_name`. See
/// [`reactor_core::reactor::Reactor::open_stream`]. Sends nothing.
///
/// Returns the stream, or null with a JSON error object in `error_out`
/// (when it is not null): `INVALID_STATE` when the session is not ready,
/// the track is not one of its input tracks, or the runtime takes no streams
/// on it.
///
/// # Safety
///
/// `handle` must be null or a live handle. `track_name` must be null or a
/// NUL-terminated C string. `error_out` must be null or writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_open_stream(
    handle: *mut ReactorHandle,
    track_name: *const c_char,
    error_out: *mut *mut c_char,
) -> *mut ReactorInputStream {
    let fail = |error: CoreError| {
        if !error_out.is_null() {
            *error_out = error_details_ptr(&error, "open_stream");
        }
        std::ptr::null_mut()
    };
    if handle.is_null() {
        return fail(invalid("no active handle"));
    }
    if track_name.is_null() {
        return fail(invalid("track_name is null"));
    }
    let track = CStr::from_ptr(track_name).to_string_lossy();
    match (*handle).reactor.open_stream(&track) {
        Ok(stream) => {
            let id = CString::new(stream.id()).unwrap_or_default();
            Box::into_raw(Box::new(ReactorInputStream { stream, id }))
        }
        Err(error) => fail(error),
    }
}

/// The stream's id, as the runtime's refusals and the model's frame
/// metadata name it. Borrowed: valid until [`reactor_input_stream_free`],
/// never freed by the caller. Null only if `stream` is null.
///
/// # Safety
///
/// `stream` must be null or a live stream.
#[no_mangle]
pub unsafe extern "C" fn reactor_input_stream_id(
    stream: *const ReactorInputStream,
) -> *const c_char {
    if stream.is_null() {
        return std::ptr::null();
    }
    (*stream).id.as_ptr()
}

/// Send interleaved PCM: `samples_per_channel` frames of `num_channels`
/// channels at `sample_rate`, from 8000 to 192000 Hz with 1 to 8 channels.
/// See [`InputStream::write_audio`].
///
/// Null on success, sent. On failure a JSON error object, and nothing sent.
///
/// # Safety
///
/// `stream` must be null or a live stream. `data` must point to at least
/// `samples_per_channel * num_channels` readable `int16_t`s.
#[no_mangle]
pub unsafe extern "C" fn reactor_input_stream_write_audio(
    stream: *mut ReactorInputStream,
    data: *const i16,
    samples_per_channel: u32,
    sample_rate: u32,
    num_channels: u32,
) -> *mut c_char {
    let result = (|| {
        if stream.is_null() {
            return Err(invalid("stream is null"));
        }
        let samples: &[i16] = if samples_per_channel == 0 {
            &[]
        } else {
            if data.is_null() {
                return Err(invalid("data is null"));
            }
            // Checked before the slice: both counts come from foreign callers.
            let count = (samples_per_channel as usize)
                .checked_mul(num_channels as usize)
                .filter(|n| *n <= isize::MAX as usize / std::mem::size_of::<i16>())
                .ok_or_else(|| invalid("samples_per_channel * num_channels overflows"))?;
            std::slice::from_raw_parts(data, count)
        };
        (*stream)
            .stream
            .write_audio(samples, sample_rate, num_channels)
    })();
    error_or_null(result, "write_audio")
}

/// Send one BGRA picture, `width` by `height`, of `len` bytes, stamped with
/// `capture_time_us` when `has_capture_time` is not zero. See
/// [`InputStream::write_video`].
///
/// Null on success, sent. On failure a JSON error object, and nothing sent:
/// `INVALID_STATE` when `len` is not `width * height * 4`,
/// `MESSAGE_TOO_LARGE` when the picture does not fit in one data-channel
/// message.
///
/// # Safety
///
/// `stream` must be null or a live stream. `data` must point to at least
/// `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn reactor_input_stream_write_video(
    stream: *mut ReactorInputStream,
    data: *const u8,
    len: usize,
    width: u32,
    height: u32,
    has_capture_time: c_int,
    capture_time_us: i64,
) -> *mut c_char {
    let result = (|| {
        if stream.is_null() {
            return Err(invalid("stream is null"));
        }
        if data.is_null() || len == 0 {
            return Err(invalid("data is empty"));
        }
        let pixels = std::slice::from_raw_parts(data, len);
        let capture_time = (has_capture_time != 0).then_some(capture_time_us);
        (*stream)
            .stream
            .write_video(pixels, width, height, PixelLayout::Bgra, capture_time)
    })();
    error_or_null(result, "write_video")
}

/// End the stream. See [`InputStream::end`]: a stream that has ended returns
/// null and sends nothing; a refused one returns `stream_refused`.
///
/// Null on success. On failure a JSON error object; the stream stays open.
///
/// # Safety
///
/// `stream` must be null or a live stream.
#[no_mangle]
pub unsafe extern "C" fn reactor_input_stream_end(stream: *mut ReactorInputStream) -> *mut c_char {
    if stream.is_null() {
        return error_or_null(Err(invalid("stream is null")), "end_stream");
    }
    error_or_null((*stream).stream.end(), "end_stream")
}

/// Release the stream. One that sent frames and has not ended is ended
/// first, best effort.
///
/// # Safety
///
/// `stream` must be null or a live stream, not in use by another call, and
/// must not be used again.
#[no_mangle]
pub unsafe extern "C" fn reactor_input_stream_free(stream: *mut ReactorInputStream) {
    if !stream.is_null() {
        drop(Box::from_raw(stream));
    }
}

fn error_or_null(result: Result<(), CoreError>, operation: &str) -> *mut c_char {
    match result {
        Ok(()) => std::ptr::null_mut(),
        Err(error) => error_details_ptr(&error, operation),
    }
}

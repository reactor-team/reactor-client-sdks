//! Errors handed back to the host: as text in an `error_out` parameter, or
//! as the JSON payload of a [`CoreError`].

use std::ffi::CString;
use std::os::raw::{c_char, c_int};

use reactor_core::error::CoreError;

/// A status and its message.
pub type Failure = (c_int, String);

/// Store `message` in `error_out` when the caller asked for it, and return
/// `status`.
///
/// # Safety
///
/// `error_out` must be null or valid for a write of one pointer. The string
/// stored there is the caller's to release, with the library's free function.
pub unsafe fn fail(error_out: *mut *mut c_char, (status, message): Failure) -> c_int {
    if !error_out.is_null() {
        // A message with an interior NUL loses the rest rather than the whole.
        let message = message.split('\0').next().unwrap_or_default();
        *error_out = CString::new(message)
            .map(CString::into_raw)
            .unwrap_or(std::ptr::null_mut());
    }
    status
}

/// A last-resort error payload, for the case where serialising the real one fails.
///
/// Reaching this means something is very wrong, but a host waiting on a completion
/// must still be given a well-formed object — dropping the call would leave it
/// awaiting forever, which is a worse failure than a vague error.
pub fn fallback_error_json(message: &str) -> String {
    serde_json::json!({
        "code": reactor_core::error::codes::INTERNAL_ERROR,
        "message": message,
        "recoverable": false,
    })
    .to_string()
}

/// Serialise a `CoreError` into the JSON payload every completion reports.
pub fn error_json(err: &CoreError, operation: &str) -> Option<CString> {
    let details = err.details(Some(operation));
    let json =
        serde_json::to_string(&details).unwrap_or_else(|_| fallback_error_json(&details.message));
    CString::new(json).ok()
}

/// [`error_json`] on the heap, for a synchronous caller with no completion
/// callback to hand it to instead.
pub fn error_details_ptr(err: &CoreError, operation: &str) -> *mut c_char {
    error_json(err, operation)
        .map(|cs| cs.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

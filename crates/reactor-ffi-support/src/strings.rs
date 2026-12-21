//! C strings in and out.
//!
//! The function a host releases a returned string with is a C export, so it
//! stays in each library; strings made here are released with it.

use std::ffi::{CStr, CString};
use std::os::raw::c_char;

/// A nullable C string, copied.
///
/// # Safety
///
/// `s` must be null or a NUL-terminated C string, valid for reads for the
/// duration of the call.
pub unsafe fn opt_string(s: *const c_char) -> Option<String> {
    if s.is_null() {
        None
    } else {
        Some(CStr::from_ptr(s).to_string_lossy().into_owned())
    }
}

/// `text` as a C string, with any NUL dropped.
pub fn c_string(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

//! Process setup a platform needs before the rest of this crate works.
//!
//! The entry points a platform calls (`JNI_OnLoad`) are C exports, so they
//! stay in each library and call these.

/// What a library's `JNI_OnLoad` does: hand libwebrtc the process JavaVM, and
/// report the JNI version the library needs.
///
/// # Safety
///
/// `vm` must be the process JavaVM the Android runtime passes on load.
#[cfg(target_os = "android")]
pub unsafe fn android_on_load(vm: *mut jni::sys::JavaVM) -> jni::sys::jint {
    // SAFETY: `vm` is the process JavaVM the Android runtime passes on load.
    unsafe { reactor_webrtc::platform::android_init(vm as *mut std::ffi::c_void) };
    jni::sys::JNI_VERSION_1_6
}

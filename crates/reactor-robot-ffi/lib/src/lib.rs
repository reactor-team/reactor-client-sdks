//! `libreactor_robot`, the C library of the Reactor Robot SDK.
//!
//! Every entry point is in the `reactor-robot-ffi` crate, and
//! `include/reactor_robot.h` declares them. This crate only links that one
//! into a `cdylib` and a `staticlib` named `reactor_robot`; the entry points
//! are `#[no_mangle]`, so the library exports them as they are.
//!
//! It exports no `JNI_OnLoad`: no Android SDK ships this library. A build
//! for Android adds one that calls
//! `reactor_ffi_support::platform::android_on_load`, as `libreactor_ffi` does.

pub use reactor_robot_ffi::*;

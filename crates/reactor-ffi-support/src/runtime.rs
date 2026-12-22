//! Each linked C library's async runtime, the logger it starts, and the
//! background tasks a handle owns.
//!
//! This crate is an `rlib`, so each C library that links it gets its own copy
//! of everything here: its own `RUNTIME` and worker pool, its own logger
//! setup, and its own tracked tasks. Two such libraries loaded into one
//! process run two separate runtimes and share none of this state.

use std::sync::{Arc, Mutex};

static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();

/// The multi-threaded tokio runtime for this linked C library, built on first
/// use. Building it also starts the logger; see [`init_logger`].
pub fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        init_logger();
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime")
    })
}

/// Start `env_logger` (`RUST_LOG`), unless a logger is already set.
///
/// The `log` facade is linked into each C library too, so "already set" means
/// set for this library: each library that links this crate sets up its own
/// logger.
pub fn init_logger() {
    let _ = env_logger::builder().try_init();
}

/// Background tasks this handle owns, so `reactor_destroy` can stop them.
///
/// Without this the handle leaks: the peer-event pump holds an `Arc<Reactor>`, and
/// `Reactor` owns the `Dispatcher` whose sender feeds the event pump, so neither
/// stream ever ends and neither task ever exits. The heartbeat and the client-stats
/// reporter leak the same way — they stop on a session epoch change, which
/// destroying a handle does not cause.
pub type TaskSet = Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>;

/// Spawn a task the handle will stop on destroy.
///
/// Finished handles are reaped first: `connect` and `reconnect` each add a
/// heartbeat and a client-stats reporter, and a long-lived client should not
/// accumulate them.
pub fn spawn_tracked(
    tasks: &TaskSet,
    future: impl std::future::Future<Output = ()> + Send + 'static,
) {
    let handle = runtime().spawn(future);
    let mut tasks = tasks.lock().unwrap();
    tasks.retain(|t| !t.is_finished());
    tasks.push(handle);
}

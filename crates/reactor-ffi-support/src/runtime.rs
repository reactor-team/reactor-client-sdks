//! The process's async runtime, the logger it starts, and the background
//! tasks a handle owns.

use std::sync::{Arc, Mutex};

static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();

/// The process-wide multi-threaded tokio runtime, built on first use. Building
/// it also starts the logger; see [`init_logger`].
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

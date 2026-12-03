//! `reactor-robot-ros2`, the robot SDK's bridge to ROS 2.
//!
//! It reads its YAML configuration ([`config`]), starts its ROS 2 node, and
//! connects a robot to the model the configuration names, publishing the
//! cameras it lists. It keeps the robot connected, reconnecting as the SDK
//! does, until it is interrupted (Ctrl-C), then disconnects it.
//!
//! The node comes with the `ros` feature, built against the ROS 2
//! distribution sourced in the environment. Without it the bridge does the
//! rest, with no node, so its configuration and its connection can be tried
//! on a machine without ROS 2.
//!
//! Logs go to stderr, at `info` unless `RUST_LOG` says otherwise. It exits
//! with 0 once interrupted, 1 when its configuration cannot be read, its node
//! cannot start or its robot cannot connect, and 2 for a command line it
//! cannot read.

mod config;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;

use reactor_ffi::robot::{block_on, connect, ReactorRobot};

use crate::config::BridgeConfig;

const USAGE: &str = "\
usage: reactor-robot-ros2 <CONFIG>

Reads the bridge's configuration from the YAML file CONFIG, starts its ROS 2
node, and connects a robot to the model it names, until interrupted.

A session on the coordinator takes a token from the REACTOR_JWT environment
variable; a local runtime (reactor.local: true) needs none.";

const JWT_ENV: &str = "REACTOR_JWT";

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [flag] if matches!(flag.as_str(), "-h" | "--help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        [flag] if flag.starts_with('-') => usage_error(&format!("unknown option {flag:?}")),
        [path] => run(&PathBuf::from(path)),
        [] => usage_error("no configuration file"),
        _ => usage_error("one configuration file only"),
    }
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("reactor-robot-ros2: {message}\n\n{USAGE}");
    ExitCode::from(2)
}

fn failed(message: &str) -> ExitCode {
    eprintln!("reactor-robot-ros2: {message}");
    ExitCode::FAILURE
}

fn run(path: &std::path::Path) -> ExitCode {
    let config = match BridgeConfig::load(path) {
        Ok(config) => config,
        Err(error) => return failed(&format!("{}: {error}", path.display())),
    };
    let jwt = std::env::var(JWT_ENV).ok().filter(|t| !t.is_empty());
    if jwt.is_none() && !config.reactor.local {
        return failed(&format!(
            "a session on the coordinator needs a token in {JWT_ENV}, or set reactor.local"
        ));
    }
    // The node starts before the session, so a ROS 2 environment that is
    // not set up fails without starting one.
    let mut node = match node::Node::start(&config) {
        Ok(node) => node,
        Err(message) => return failed(&format!("could not start the node: {message}")),
    };
    for camera in &config.cameras {
        log::info!("camera {:?}: topic {}", camera.name, camera.topic);
    }
    log::info!(
        "connecting a robot to {} at {}",
        config.reactor.model,
        config.reactor.api_url
    );
    let handle = match connect(config.robot_config(), jwt) {
        Ok(handle) => handle,
        Err((_, message)) => return failed(&format!("could not connect: {message}")),
    };
    log_connected(&handle);
    // Only once connected: until then, Ctrl-C stops the process as usual.
    let interrupted = interrupt_channel();
    node.spin_until(&interrupted);
    log::info!("interrupted; disconnecting");
    handle.close();
    ExitCode::SUCCESS
}

fn log_connected(handle: &ReactorRobot) {
    let robot = handle.robot();
    log::info!(
        "connected to session {}, publishing {:?}",
        robot.session_id().unwrap_or_default(),
        robot.cameras()
    );
}

/// A channel that receives once, when the process is interrupted.
fn interrupt_channel() -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        if let Err(error) = block_on(tokio::signal::ctrl_c()) {
            log::error!("cannot wait for Ctrl-C ({error}); stopping");
        }
        let _ = tx.send(());
    });
    rx
}

/// The bridge's ROS 2 node.
#[cfg(feature = "ros")]
mod node {
    use std::sync::mpsc::{Receiver, TryRecvError};
    use std::time::Duration;

    use crate::config::BridgeConfig;

    /// How long one turn of the node's executor waits for work, which bounds
    /// how long an interrupt waits to be seen.
    const SPIN_PERIOD: Duration = Duration::from_millis(100);

    pub struct Node(r2r::Node);

    impl Node {
        /// Starts the node the configuration names, in a ROS 2 context of
        /// its own.
        pub fn start(config: &BridgeConfig) -> Result<Self, String> {
            let context = r2r::Context::create().map_err(|e| e.to_string())?;
            let node = r2r::Node::create(context, &config.node.name, &config.node.namespace)
                .map_err(|e| e.to_string())?;
            log::info!(
                "ROS 2 node {:?} in namespace {:?}",
                config.node.name,
                config.node.namespace
            );
            Ok(Self(node))
        }

        /// Runs the node's executor until `interrupted` receives, or its
        /// sender is gone.
        pub fn spin_until(&mut self, interrupted: &Receiver<()>) {
            while let Err(TryRecvError::Empty) = interrupted.try_recv() {
                self.0.spin_once(SPIN_PERIOD);
            }
        }
    }
}

/// No node: the bridge was built without ROS 2.
#[cfg(not(feature = "ros"))]
mod node {
    use std::sync::mpsc::Receiver;

    use crate::config::BridgeConfig;

    pub struct Node;

    impl Node {
        pub fn start(_: &BridgeConfig) -> Result<Self, String> {
            log::warn!("built without the `ros` feature: no ROS 2 node runs");
            Ok(Self)
        }

        /// Waits until `interrupted` receives, or its sender is gone.
        pub fn spin_until(&mut self, interrupted: &Receiver<()>) {
            let _ = interrupted.recv();
        }
    }
}

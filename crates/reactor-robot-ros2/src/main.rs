//! `reactor-robot-ros2`, the robot SDK's bridge to ROS 2.
//!
//! It reads its YAML configuration ([`config`]), starts its ROS 2 node, and
//! connects a robot to the model the configuration names, publishing the
//! cameras it lists. It subscribes to each camera's topic and sends their
//! images as captures, each stamped from the images' `header.stamp`
//! ([`cameras`]), and puts into each capture the state its state topics
//! gave nearest its stamp ([`state`]). It publishes the policy's actions, and
//! the robot's holds, on the topic its `actions` section names, as a joint
//! trajectory or as JSON ([`actions`]). It keeps the robot connected,
//! reconnecting as the SDK does, until it is interrupted (Ctrl-C), then
//! disconnects it.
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

// Without the node, no topic takes the actions: what publishes them is built
// and tested all the same.
#[cfg_attr(not(feature = "ros"), allow(dead_code))]
mod actions;
// Without the node, nothing delivers a camera's messages: what reads them
// is built and tested all the same.
#[cfg_attr(not(feature = "ros"), allow(dead_code))]
mod cameras;
mod config;
// As the cameras: nothing delivers a state message without the node.
#[cfg_attr(not(feature = "ros"), allow(dead_code))]
mod state;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{mpsc, Arc};

use reactor_ffi::robot::{block_on, connect, ReactorRobot};

use crate::actions::ActionsBridge;
use crate::cameras::{CameraHub, CaptureLoop};
use crate::config::BridgeConfig;
use crate::state::StateHub;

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
    let actions = match start_actions(&config, &mut node, &handle) {
        Ok(actions) => actions,
        Err(message) => {
            handle.close();
            return failed(&message);
        }
    };
    let captures = match start_cameras(&config, &mut node, &handle) {
        Ok(captures) => captures,
        Err(message) => {
            handle.close();
            return failed(&message);
        }
    };
    // Only once connected: until then, Ctrl-C stops the process as usual.
    let interrupted = interrupt_channel();
    node.spin_until(&interrupted);
    log::info!("interrupted; disconnecting");
    if let Some((hub, states, captures)) = captures {
        let stats = captures.stop();
        log::info!(
            "sent {} captures ({} ticks without a new frame, {} missed, {} not sent)",
            stats.captures,
            stats.idle_ticks,
            stats.missed_ticks,
            stats.send_errors
        );
        for (name, camera) in hub.stats() {
            log::info!("camera {name:?}: {camera:?}");
        }
        for (topic, state) in states.stats() {
            log::info!("state {topic:?}: {state:?}");
        }
    }
    if let Some(actions) = actions {
        log::info!("actions: {:?}", actions.stats());
    }
    handle.close();
    ExitCode::SUCCESS
}

/// Publishes the policy's actions, and the robot's holds, as the `actions`
/// section says; `None` when there is none.
fn start_actions(
    config: &BridgeConfig,
    node: &mut node::Node,
    handle: &ReactorRobot,
) -> Result<Option<Arc<ActionsBridge>>, String> {
    let Some(section) = &config.actions else {
        log::info!("no actions section: the policy's actions are not published");
        return Ok(None);
    };
    let publish = node
        .publisher(&section.topic, section.ros_type())
        .map_err(|message| format!("could not publish the actions: {message}"))?;
    log::info!(
        "actions: publishing on {} ({})",
        section.topic,
        section.ros_type()
    );
    let bridge = Arc::new(ActionsBridge::new(section.clone(), publish));
    let robot = handle.robot();
    let (chunks, clock) = (Arc::clone(&bridge), robot.clock());
    // A refusal is logged and counted by the bridge.
    robot.on_actions(move |actions| drop(chunks.chunk(&actions, clock.now_us())));
    let holds = Arc::clone(&bridge);
    robot.on_hold(move |hold| {
        log::info!("holding: {}", hold.reason);
        holds.hold(&hold);
    });
    Ok(Some(bridge))
}

/// The cameras, the state topics, and the loop that sends their captures.
type Captures = (Arc<CameraHub>, Arc<StateHub>, CaptureLoop);

/// Subscribes to the cameras' and the state's topics and starts sending
/// their captures to the robot; `None` when no camera is listed.
fn start_cameras(
    config: &BridgeConfig,
    node: &mut node::Node,
    handle: &ReactorRobot,
) -> Result<Option<Captures>, String> {
    if config.cameras.is_empty() {
        log::info!("no camera listed: the bridge sends no capture");
        if !config.state.is_empty() {
            log::warn!("the state topics listed are not read: a camera's frames start captures");
        }
        return Ok(None);
    }
    let robot = Arc::clone(handle.robot());
    let (schedule, reference) =
        cameras::schedule(&config.capture, &config.cameras, robot.model_hz())?;
    log::info!(
        "capturing {schedule:?}, grouped on camera {:?}",
        config.cameras[reference].name
    );
    let hub = Arc::new(CameraHub::new(&config.cameras, reference, robot.clock()));
    node.subscribe_cameras(&config.cameras, &hub)
        .map_err(|message| format!("could not subscribe to the cameras: {message}"))?;
    let states = Arc::new(StateHub::new(&config.state, robot.clock()));
    node.subscribe_state(&config.state, &states)
        .map_err(|message| format!("could not subscribe to the state topics: {message}"))?;
    let filler = Arc::clone(&states);
    let captures = CaptureLoop::start(Arc::clone(&hub), schedule, move |mut capture| {
        filler.fill(&mut capture);
        robot.send(capture).map(drop).map_err(|e| e.to_string())
    });
    Ok(Some((hub, states, captures)))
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
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures::executor::LocalPool;
    use futures::task::LocalSpawnExt;
    use futures::StreamExt;

    use crate::actions::Publish;
    use crate::cameras::{ros_type, CameraHub};
    use crate::config::{BridgeConfig, CameraEntry, StateEntry};
    use crate::state::StateHub;

    /// How long one turn of the node's executor waits for work, which bounds
    /// how long an interrupt waits to be seen.
    const SPIN_PERIOD: Duration = Duration::from_millis(100);

    pub struct Node {
        node: r2r::Node,
        /// Runs the subscriptions' streams, on the thread that spins.
        pool: LocalPool,
    }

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
            Ok(Self {
                node,
                pool: LocalPool::new(),
            })
        }

        /// Subscribes to the topic of each camera, untyped, with the
        /// sensor-data QoS, and hands each message to `hub` as it arrives.
        pub fn subscribe_cameras(
            &mut self,
            cameras: &[CameraEntry],
            hub: &Arc<CameraHub>,
        ) -> Result<(), String> {
            for (index, camera) in cameras.iter().enumerate() {
                let mut messages = self
                    .node
                    .subscribe_untyped(
                        &camera.topic,
                        ros_type(camera.kind),
                        r2r::QosProfile::sensor_data(),
                    )
                    .map_err(|e| format!("{}: {e}", camera.topic))?;
                let hub = Arc::clone(hub);
                let name = camera.name.clone();
                self.pool
                    .spawner()
                    .spawn_local(async move {
                        while let Some(message) = messages.next().await {
                            match message {
                                // A refusal is logged and counted by the hub.
                                Ok(message) => drop(hub.receive(index, &message)),
                                Err(error) => {
                                    log::warn!("camera {name:?}: unreadable message: {error}")
                                }
                            }
                        }
                    })
                    .map_err(|e| e.to_string())?;
                log::info!(
                    "camera {:?}: subscribed to {} ({})",
                    camera.name,
                    camera.topic,
                    ros_type(camera.kind)
                );
            }
            Ok(())
        }

        /// Subscribes to the topic of each state entry, untyped, with the
        /// sensor-data QoS, which takes a reliable publisher's messages as
        /// well, and hands each message to `hub` as it arrives.
        pub fn subscribe_state(
            &mut self,
            entries: &[StateEntry],
            hub: &Arc<StateHub>,
        ) -> Result<(), String> {
            for (index, entry) in entries.iter().enumerate() {
                let mut messages = self
                    .node
                    .subscribe_untyped(&entry.topic, &entry.kind, r2r::QosProfile::sensor_data())
                    .map_err(|e| format!("{}: {e}", entry.topic))?;
                let hub = Arc::clone(hub);
                let topic = entry.topic.clone();
                self.pool
                    .spawner()
                    .spawn_local(async move {
                        while let Some(message) = messages.next().await {
                            match message {
                                // A refusal is logged and counted by the hub.
                                Ok(message) => drop(hub.receive(index, &message)),
                                Err(error) => {
                                    log::warn!("state {topic:?}: unreadable message: {error}")
                                }
                            }
                        }
                    })
                    .map_err(|e| e.to_string())?;
                log::info!("state: subscribed to {} ({})", entry.topic, entry.kind);
            }
            Ok(())
        }

        /// A publisher on `topic` of messages of `kind`, given as JSON, with
        /// the default QoS: reliable, as a controller's command topic is.
        pub fn publisher(&mut self, topic: &str, kind: &str) -> Result<Publish, String> {
            let publisher = self
                .node
                .create_publisher_untyped(topic, kind, r2r::QosProfile::default())
                .map_err(|e| format!("{topic}: {e}"))?;
            // Published from the SDK's threads, one at a time.
            let publisher = Mutex::new(publisher);
            Ok(Box::new(move |message| {
                publisher
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .publish(message)
                    .map_err(|e| e.to_string())
            }))
        }

        /// Runs the node's executor, and the subscriptions it feeds, until
        /// `interrupted` receives, or its sender is gone.
        pub fn spin_until(&mut self, interrupted: &Receiver<()>) {
            while let Err(TryRecvError::Empty) = interrupted.try_recv() {
                self.node.spin_once(SPIN_PERIOD);
                self.pool.run_until_stalled();
            }
        }
    }
}

/// No node: the bridge was built without ROS 2.
#[cfg(not(feature = "ros"))]
mod node {
    use std::sync::mpsc::Receiver;
    use std::sync::Arc;

    use crate::actions::Publish;
    use crate::cameras::CameraHub;
    use crate::config::{BridgeConfig, CameraEntry, StateEntry};
    use crate::state::StateHub;

    pub struct Node;

    impl Node {
        pub fn start(_: &BridgeConfig) -> Result<Self, String> {
            log::warn!("built without the `ros` feature: no ROS 2 node runs");
            Ok(Self)
        }

        /// Subscribes to nothing: no topic delivers a frame, and no capture
        /// is sent.
        pub fn subscribe_cameras(
            &mut self,
            _: &[CameraEntry],
            _: &Arc<CameraHub>,
        ) -> Result<(), String> {
            log::warn!("built without the `ros` feature: no camera topic is read");
            Ok(())
        }

        /// A publisher that publishes nothing: no topic takes the actions.
        pub fn publisher(&mut self, topic: &str, _: &str) -> Result<Publish, String> {
            log::warn!("built without the `ros` feature: nothing is published on {topic}");
            Ok(Box::new(|_| Ok(())))
        }

        /// Subscribes to nothing: no state topic delivers a message.
        pub fn subscribe_state(
            &mut self,
            _: &[StateEntry],
            _: &Arc<StateHub>,
        ) -> Result<(), String> {
            Ok(())
        }

        /// Waits until `interrupted` receives, or its sender is gone.
        pub fn spin_until(&mut self, interrupted: &Receiver<()>) {
            let _ = interrupted.recv();
        }
    }
}

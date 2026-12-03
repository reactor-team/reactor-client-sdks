//! The bridge's YAML configuration.
//!
//! ```yaml
//! reactor:
//!   model: robot-echo                  # required
//!   api_url: https://api.reactor.inc   # the default
//!   local: false                       # true: a local runtime, without a token
//! node:
//!   name: reactor_robot                # the default
//!   namespace: ""                      # the default: the root namespace
//! capture:                             # when a capture is sent; one of
//!   hz: 15                             # captures a second (default: the model's rate)
//!   trigger: scene                     # one capture per frame of this camera
//! cameras:                             # the model's camera inputs to publish
//!   - name: scene                      # the track name the model declares
//!     topic: /camera/color/image_raw   # the ROS 2 topic it is read from
//!     type: image                      # image (the default) or compressed_image
//! ```
//!
//! Every key outside these is refused, so a misspelt one fails at startup
//! rather than being ignored.

use std::collections::HashSet;
use std::path::Path;

use reactor_robot::RobotConfig;
use serde::Deserialize;

/// Where a robot's session is started when `reactor.api_url` is not given.
pub const DEFAULT_API_URL: &str = "https://api.reactor.inc";

/// The node's name when `node.name` is not given.
pub const DEFAULT_NODE_NAME: &str = "reactor_robot";

/// The bridge's configuration, as read from its YAML file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeConfig {
    /// The model the robot connects to, and where.
    pub reactor: ReactorSection,
    /// The ROS 2 node the bridge runs as.
    #[serde(default)]
    pub node: NodeSection,
    /// When the bridge sends a capture of its cameras.
    #[serde(default)]
    pub capture: CaptureSection,
    /// The cameras the robot publishes, in this order. None, the default,
    /// publishes every camera the model declares.
    #[serde(default)]
    pub cameras: Vec<CameraEntry>,
}

/// The `reactor` section: the model and where its session is started.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReactorSection {
    /// The model to start a session of.
    pub model: String,
    /// The coordinator, or the local runtime when `local` is set.
    #[serde(default = "default_api_url")]
    pub api_url: String,
    /// Talk to a local runtime's HTTP API, without a token.
    #[serde(default)]
    pub local: bool,
}

/// The `node` section: the name and namespace of the ROS 2 node.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSection {
    /// The node's name, [`DEFAULT_NODE_NAME`] by default.
    #[serde(default = "default_node_name")]
    pub name: String,
    /// The node's namespace; empty, the default, is the root namespace.
    #[serde(default)]
    pub namespace: String,
}

impl Default for NodeSection {
    fn default() -> Self {
        Self {
            name: default_node_name(),
            namespace: String::new(),
        }
    }
}

/// The `capture` section: when the bridge sends a capture of its cameras.
///
/// Either at `hz` captures a second, or one capture per frame of the camera
/// `trigger` names; with neither, at the rate the model states. See
/// [`cameras`](crate::cameras) for what a capture holds.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureSection {
    /// Captures a second, above zero.
    pub hz: Option<f64>,
    /// The camera, one of `cameras`, each of whose frames starts a capture.
    pub trigger: Option<String>,
}

/// The ROS 2 message type a camera's topic carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageType {
    /// `sensor_msgs/msg/Image`, raw pixels: `rgb8`, `bgr8`, `mono8` or
    /// `yuv422`. The default.
    #[default]
    Image,
    /// `sensor_msgs/msg/CompressedImage`, a JPEG or a PNG.
    CompressedImage,
}

/// One camera the robot publishes, and the topic it is read from.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraEntry {
    /// The camera's track name, a video input the model declares.
    pub name: String,
    /// The ROS 2 topic its images are read from.
    pub topic: String,
    /// The message type of the topic, [`ImageType::Image`] by default.
    #[serde(default, rename = "type")]
    pub kind: ImageType,
}

fn default_api_url() -> String {
    DEFAULT_API_URL.to_owned()
}

fn default_node_name() -> String {
    DEFAULT_NODE_NAME.to_owned()
}

/// Why a configuration could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file could not be read.
    #[error("could not read {path}: {source}")]
    Io {
        /// The file asked for.
        path: String,
        /// What reading it failed with.
        source: std::io::Error,
    },
    /// The YAML is not a configuration: malformed, a key missing or unknown,
    /// or a value of the wrong type.
    #[error("{0}")]
    Yaml(#[from] serde_yaml::Error),
    /// The YAML is a configuration, but one of its values is not valid.
    #[error("{0}")]
    Invalid(String),
}

impl BridgeConfig {
    /// Reads and checks the configuration in the file at `path`.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Io`] when the file cannot be read, and the errors of
    /// [`BridgeConfig::parse`] for what it holds.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::parse(&text)
    }

    /// Reads and checks a configuration from its YAML text.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Yaml`] when the text is not a configuration, and
    /// [`ConfigError::Invalid`] when a value is not valid: an empty model or
    /// URL, a node name or namespace ROS 2 refuses, a camera without a name
    /// or topic, or named twice, a capture rate not above zero, or a
    /// capture trigger that is not one of the cameras, or set with a rate.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let config: BridgeConfig = serde_yaml::from_str(text)?;
        config.check()?;
        Ok(config)
    }

    /// The configuration of the robot the bridge connects.
    pub fn robot_config(&self) -> RobotConfig {
        RobotConfig::new(&self.reactor.api_url, &self.reactor.model)
            .with_local(self.reactor.local)
            .with_cameras(self.cameras.iter().map(|camera| camera.name.clone()))
    }

    fn check(&self) -> Result<(), ConfigError> {
        let invalid = |message: String| Err(ConfigError::Invalid(message));
        if self.reactor.model.trim().is_empty() {
            return invalid("reactor.model is empty".into());
        }
        if self.reactor.api_url.trim().is_empty() {
            return invalid("reactor.api_url is empty".into());
        }
        if !is_ros_name(&self.node.name) {
            return invalid(format!(
                "node.name {:?} is not a ROS 2 node name: letters, digits and \
                 underscores, not starting with a digit",
                self.node.name
            ));
        }
        if !is_ros_namespace(&self.node.namespace) {
            return invalid(format!(
                "node.namespace {:?} is not a ROS 2 namespace: empty, or `/` \
                 followed by names separated by `/`",
                self.node.namespace
            ));
        }
        let mut names = HashSet::new();
        for (index, camera) in self.cameras.iter().enumerate() {
            if camera.name.is_empty() {
                return invalid(format!("cameras[{index}].name is empty"));
            }
            if camera.topic.is_empty() {
                return invalid(format!("cameras[{index}].topic is empty"));
            }
            if !names.insert(camera.name.as_str()) {
                return invalid(format!("camera {:?} is listed twice", camera.name));
            }
        }
        if let Some(hz) = self.capture.hz {
            if !(hz.is_finite() && hz > 0.0) {
                return invalid(format!("capture.hz {hz} is not a rate above zero"));
            }
        }
        if let Some(trigger) = &self.capture.trigger {
            if self.capture.hz.is_some() {
                return invalid("capture.hz and capture.trigger are both set; set one".into());
            }
            if !names.contains(trigger.as_str()) {
                return invalid(format!(
                    "capture.trigger {trigger:?} is not one of the cameras listed"
                ));
            }
        }
        Ok(())
    }
}

/// Whether `name` is a valid ROS 2 name token: letters, digits and
/// underscores, not empty and not starting with a digit.
fn is_ros_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    }
}

/// Whether `namespace` is a valid ROS 2 node namespace: empty, `/`, or `/`
/// followed by name tokens separated by `/`.
fn is_ros_namespace(namespace: &str) -> bool {
    if namespace.is_empty() || namespace == "/" {
        return true;
    }
    match namespace.strip_prefix('/') {
        Some(rest) => rest.split('/').all(is_ros_name),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "
reactor:
  model: robot-echo
  api_url: http://localhost:8080
  local: true
node:
  name: arm_bridge
  namespace: /lab/arm
capture:
  trigger: wrist
cameras:
  - name: scene
    topic: /camera/color/image_raw
  - name: wrist
    topic: /wrist/image_raw/compressed
    type: compressed_image
";

    fn error_of(text: &str) -> String {
        BridgeConfig::parse(text).unwrap_err().to_string()
    }

    #[test]
    fn a_full_configuration_is_read() {
        let config = BridgeConfig::parse(FULL).unwrap();
        assert_eq!(config.reactor.model, "robot-echo");
        assert_eq!(config.reactor.api_url, "http://localhost:8080");
        assert!(config.reactor.local);
        assert_eq!(config.node.name, "arm_bridge");
        assert_eq!(config.node.namespace, "/lab/arm");
        assert_eq!(
            config.cameras,
            [
                CameraEntry {
                    name: "scene".into(),
                    topic: "/camera/color/image_raw".into(),
                    kind: ImageType::Image,
                },
                CameraEntry {
                    name: "wrist".into(),
                    topic: "/wrist/image_raw/compressed".into(),
                    kind: ImageType::CompressedImage,
                },
            ]
        );
        assert_eq!(
            config.capture,
            CaptureSection {
                hz: None,
                trigger: Some("wrist".into()),
            }
        );
    }

    #[test]
    fn a_capture_is_sent_at_a_rate_or_on_a_camera() {
        let cameras = "cameras:\n  - name: scene\n    topic: /a\n";
        let config = BridgeConfig::parse(&format!(
            "reactor:\n  model: m\ncapture:\n  hz: 15\n{cameras}"
        ))
        .unwrap();
        assert_eq!(config.capture.hz, Some(15.0));
        assert_eq!(config.capture.trigger, None);

        for hz in ["0", "-1", ".nan", ".inf"] {
            let text = format!("reactor:\n  model: m\ncapture:\n  hz: {hz}\n{cameras}");
            assert!(error_of(&text).contains("not a rate above zero"), "{hz}");
        }
        assert!(error_of(&format!(
            "reactor:\n  model: m\ncapture:\n  hz: 15\n  trigger: scene\n{cameras}"
        ))
        .contains("both set"));
        assert!(error_of(&format!(
            "reactor:\n  model: m\ncapture:\n  trigger: wrist\n{cameras}"
        ))
        .contains("\"wrist\" is not one of the cameras"));
        assert!(error_of("reactor:\n  model: m\ncapture:\n  rate: 15\n").contains("rate"));
    }

    #[test]
    fn a_camera_reads_raw_images_unless_it_says_compressed() {
        let config = BridgeConfig::parse(FULL).unwrap();
        assert_eq!(config.cameras[0].kind, ImageType::Image);
        assert_eq!(config.cameras[1].kind, ImageType::CompressedImage);
        assert!(error_of(
            "reactor:\n  model: m\ncameras:\n  - name: scene\n    topic: /a\n    type: depth\n"
        )
        .contains("depth"));
    }

    #[test]
    fn only_the_model_is_required() {
        let config = BridgeConfig::parse("reactor:\n  model: robot-echo\n").unwrap();
        assert_eq!(config.reactor.api_url, DEFAULT_API_URL);
        assert!(!config.reactor.local);
        assert_eq!(config.node, NodeSection::default());
        assert_eq!(config.node.name, DEFAULT_NODE_NAME);
        assert_eq!(config.node.namespace, "");
        assert!(config.cameras.is_empty());
        assert_eq!(config.capture, CaptureSection::default());
    }

    #[test]
    fn the_robot_publishes_the_cameras_listed_on_the_runtime_named() {
        let robot = BridgeConfig::parse(FULL).unwrap().robot_config();
        assert_eq!(robot.model, "robot-echo");
        assert_eq!(robot.api_url, "http://localhost:8080");
        assert!(robot.local);
        assert_eq!(robot.cameras, ["scene", "wrist"]);

        let robot = BridgeConfig::parse("reactor:\n  model: m\n")
            .unwrap()
            .robot_config();
        assert!(!robot.local);
        assert!(robot.cameras.is_empty(), "every camera the model declares");
    }

    #[test]
    fn a_missing_model_or_section_is_refused() {
        assert!(error_of("node:\n  name: n\n").contains("reactor"));
        assert!(error_of("reactor:\n  local: true\n").contains("model"));
        assert!(error_of("reactor:\n  model: \"  \"\n").contains("reactor.model is empty"));
        assert!(error_of("reactor:\n  model: m\n  api_url: \"\"\n")
            .contains("reactor.api_url is empty"));
    }

    #[test]
    fn an_unknown_key_is_refused_rather_than_ignored() {
        assert!(error_of("reactor:\n  model: m\n  modle: n\n").contains("modle"));
        assert!(error_of("reactor:\n  model: m\nnodes: {}\n").contains("nodes"));
        assert!(error_of(
            "reactor:\n  model: m\ncameras:\n  - name: scene\n    topic: /t\n    tpoic: /u\n"
        )
        .contains("tpoic"));
    }

    #[test]
    fn a_value_of_the_wrong_type_is_refused() {
        assert!(error_of("reactor:\n  model: m\n  local: maybe\n").contains("local"));
        assert!(error_of("reactor:\n  model: m\ncameras: scene\n").contains("cameras"));
        assert!(error_of("reactor: [m]\n").contains("reactor"));
        assert!(
            BridgeConfig::parse("reactor: {model: m").is_err(),
            "malformed"
        );
        assert!(BridgeConfig::parse("").is_err(), "empty");
    }

    #[test]
    fn a_camera_needs_a_name_and_a_topic_and_is_listed_once() {
        assert!(error_of("reactor:\n  model: m\ncameras:\n  - name: scene\n").contains("topic"));
        assert!(
            error_of("reactor:\n  model: m\ncameras:\n  - name: \"\"\n    topic: /t\n")
                .contains("cameras[0].name is empty")
        );
        assert!(
            error_of("reactor:\n  model: m\ncameras:\n  - name: scene\n    topic: \"\"\n")
                .contains("cameras[0].topic is empty")
        );
        assert!(error_of(
            "reactor:\n  model: m\ncameras:\n  - name: scene\n    topic: /a\n  - name: scene\n    topic: /b\n"
        )
        .contains("\"scene\" is listed twice"));
    }

    #[test]
    fn the_node_name_and_namespace_follow_ros_2_rules() {
        for name in ["reactor_robot", "_private", "arm2"] {
            let text = format!("reactor:\n  model: m\nnode:\n  name: {name}\n");
            assert_eq!(BridgeConfig::parse(&text).unwrap().node.name, name);
        }
        for name in ["\"\"", "2arm", "arm-bridge", "arm/bridge", "\"arm bridge\""] {
            let text = format!("reactor:\n  model: m\nnode:\n  name: {name}\n");
            assert!(error_of(&text).contains("not a ROS 2 node name"), "{name}");
        }
        for namespace in ["\"\"", "/", "/lab", "/lab/arm_1"] {
            let text = format!("reactor:\n  model: m\nnode:\n  namespace: {namespace}\n");
            assert!(BridgeConfig::parse(&text).is_ok(), "{namespace}");
        }
        for namespace in ["lab", "/lab/", "//lab", "/lab/2arm", "/lab-arm"] {
            let text = format!("reactor:\n  model: m\nnode:\n  namespace: {namespace}\n");
            assert!(
                error_of(&text).contains("not a ROS 2 namespace"),
                "{namespace}"
            );
        }
    }

    #[test]
    fn a_file_is_read_and_a_missing_one_is_named() {
        let dir = std::env::temp_dir().join(format!("reactor-robot-ros2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bridge.yaml");
        std::fs::write(&path, FULL).unwrap();
        assert_eq!(
            BridgeConfig::load(&path).unwrap(),
            BridgeConfig::parse(FULL).unwrap()
        );
        std::fs::remove_dir_all(&dir).unwrap();

        let error = BridgeConfig::load(&path).unwrap_err();
        assert!(matches!(error, ConfigError::Io { .. }));
        assert!(error.to_string().contains("bridge.yaml"));
    }
}

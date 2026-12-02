//! What a robot registers, before it connects or after: a reader for each
//! camera, one for its state, and the model's fields to set.
//!
//! A robot that has the SDK run its loop ([`Robot::start`]) says what to read
//! at each tick with [`Robot::camera`] and [`Robot::state`], and what to tell
//! the model with [`Robot::set`]: each field goes as the model's
//! `set_<field>` command, with `{<field>: value}`, the way a model's input
//! fields are set.
//!
//! Both are checked as the robot connects, against what the model declares:
//!
//! * **Cameras.** Every camera with a reader must be a video input of the
//!   model, and one the robot publishes. A reader for any other fails the
//!   connect with [`RobotError::UnknownCamera`] or
//!   [`RobotError::CameraNotPublished`], naming the camera and those it could
//!   be, rather than a run that never sends that camera.
//! * **Fields.** Each field set is sent once the robot joined, before its
//!   cameras are published, so the model has it before the first frame. One
//!   the robot's role may not set, as a model without that field lists no
//!   `set_<field>`, or one the model refuses, fails the connect with
//!   [`RobotError::Set`].
//!
//! Fields set while connected are sent at once as well, and all of them again
//! at every connect.
//!
//! [`Robot::start`]: crate::Robot::start
//! [`Robot::camera`]: crate::Robot::camera
//! [`Robot::state`]: crate::Robot::state
//! [`Robot::set`]: crate::Robot::set
//! [`RobotError::UnknownCamera`]: crate::RobotError::UnknownCamera
//! [`RobotError::CameraNotPublished`]: crate::RobotError::CameraNotPublished
//! [`RobotError::Set`]: crate::RobotError::Set

use serde_json::{json, Value};

use crate::future::FutureError;
use crate::join_role::CommandError;
use crate::run::Readers;

/// The prefix of the command that sets a field of the model.
pub const SET_PREFIX: &str = "set_";

/// The command that sets `field`: `set_<field>`.
pub fn set_command(field: &str) -> String {
    format!("{SET_PREFIX}{field}")
}

/// The data of the command that sets `field` to `value`: `{<field>: value}`.
pub fn set_data(field: &str, value: &Value) -> Value {
    json!({ field: value })
}

/// Why a field was not set.
#[derive(Debug, thiserror::Error)]
pub enum SetError {
    /// The field's name is empty; no field was recorded.
    #[error("a field to set needs a name")]
    EmptyName,
    /// The command that sets the field was not sent, or the model refused it.
    #[error("could not set {field:?}: {source}")]
    Command {
        /// The field.
        field: String,
        /// Why the command failed.
        source: CommandError,
    },
    /// The set was cancelled, its outcome was already taken, or a wait on it
    /// timed out: see [`FutureError`]. The fields stay recorded.
    #[error(transparent)]
    Future(#[from] FutureError),
}

impl SetError {
    /// Whether setting it again could succeed: the request failed for a
    /// reason of the moment, as [`CoreError::recoverable`] tells.
    ///
    /// [`CoreError::recoverable`]: reactor_core::error::CoreError::recoverable
    pub fn recoverable(&self) -> bool {
        matches!(
            self,
            SetError::Command {
                source: CommandError::Core(error),
                ..
            } if error.recoverable()
        )
    }
}

/// Why the cameras with a reader do not match the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CameraMismatch {
    /// The model declares no video input of that name.
    Unknown {
        /// The camera with a reader.
        camera: String,
        /// The model's video inputs.
        available: Vec<String>,
    },
    /// The model declares it, and the robot does not publish it.
    NotPublished {
        /// The camera with a reader.
        camera: String,
        /// The cameras the robot publishes.
        published: Vec<String>,
    },
}

/// The readers and the fields a robot registered.
#[derive(Default)]
pub struct Registry {
    readers: Readers,
    fields: Vec<(String, Value)>,
}

impl Registry {
    /// Nothing registered.
    pub fn new() -> Self {
        Self::default()
    }

    /// The readers a run asks at each tick.
    pub fn readers(&self) -> &Readers {
        &self.readers
    }

    /// The readers, to register one.
    pub fn readers_mut(&mut self) -> &mut Readers {
        &mut self.readers
    }

    /// Replaces every reader.
    pub fn set_readers(&mut self, readers: Readers) {
        self.readers = readers;
    }

    /// Records `fields`, each replacing the value the field had; returns them
    /// as recorded, in order, a field given twice once with its last value.
    ///
    /// # Errors
    ///
    /// [`SetError::EmptyName`] for a field with an empty name; nothing is
    /// recorded then.
    pub fn set<I, K>(&mut self, fields: I) -> Result<Vec<(String, Value)>, SetError>
    where
        I: IntoIterator<Item = (K, Value)>,
        K: Into<String>,
    {
        let mut given: Vec<(String, Value)> = Vec::new();
        for (field, value) in fields {
            let field = field.into();
            if field.is_empty() {
                return Err(SetError::EmptyName);
            }
            match given.iter_mut().find(|(f, _)| *f == field) {
                Some((_, slot)) => *slot = value,
                None => given.push((field, value)),
            }
        }
        for (field, value) in &given {
            match self.fields.iter_mut().find(|(f, _)| f == field) {
                Some((_, slot)) => *slot = value.clone(),
                None => self.fields.push((field.clone(), value.clone())),
            }
        }
        Ok(given)
    }

    /// Every field set, in the order each was first set, with its newest
    /// value.
    pub fn fields(&self) -> Vec<(String, Value)> {
        self.fields.clone()
    }

    /// Checks every camera with a reader against `available`, the model's
    /// video inputs, and `published`, those the robot publishes.
    ///
    /// # Errors
    ///
    /// The first camera with a reader that is not in `available`, or not in
    /// `published`, in the order the readers were registered.
    pub fn check_cameras(
        &self,
        available: &[String],
        published: &[String],
    ) -> Result<(), CameraMismatch> {
        for camera in self.readers.cameras() {
            if !available.contains(&camera) {
                return Err(CameraMismatch::Unknown {
                    camera,
                    available: available.to_vec(),
                });
            }
            if !published.contains(&camera) {
                return Err(CameraMismatch::NotPublished {
                    camera,
                    published: published.to_vec(),
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::CameraFrame;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_field_is_set_with_its_own_command_and_data() {
        assert_eq!(set_command("task_description"), "set_task_description");
        assert_eq!(
            set_data("task_description", &json!("pick")),
            json!({"task_description": "pick"})
        );
    }

    #[test]
    fn fields_keep_the_order_they_were_first_set_and_their_newest_value() {
        let mut registry = Registry::new();
        let set = registry
            .set([
                ("task", json!("pick")),
                ("speed", json!(1)),
                ("task", json!("lift")),
            ])
            .unwrap();
        assert_eq!(
            set,
            [
                ("task".to_string(), json!("lift")),
                ("speed".to_string(), json!(1))
            ]
        );
        registry.set([("task", json!("place"))]).unwrap();
        assert_eq!(
            registry.fields(),
            [
                ("task".to_string(), json!("place")),
                ("speed".to_string(), json!(1))
            ]
        );
    }

    #[test]
    fn an_empty_field_name_is_refused_and_nothing_is_recorded() {
        let mut registry = Registry::new();
        let refused = registry.set([("task", json!("pick")), ("", json!(1))]);
        assert!(matches!(refused, Err(SetError::EmptyName)));
        assert!(registry.fields().is_empty());
    }

    #[test]
    fn a_camera_reader_must_be_a_video_input_the_robot_publishes() {
        let mut registry = Registry::new();
        let available = names(&["scene", "wrist"]);
        assert_eq!(registry.check_cameras(&available, &available), Ok(()));
        registry
            .readers_mut()
            .camera("scene", || Some(CameraFrame::rgb8(1, 1, vec![0; 3])));
        assert_eq!(registry.check_cameras(&available, &available), Ok(()));
        assert_eq!(
            registry.check_cameras(&available, &names(&["wrist"])),
            Err(CameraMismatch::NotPublished {
                camera: "scene".into(),
                published: names(&["wrist"]),
            })
        );
        registry.readers_mut().camera("elbow", || None);
        assert_eq!(
            registry.check_cameras(&available, &available),
            Err(CameraMismatch::Unknown {
                camera: "elbow".into(),
                available,
            })
        );
    }
}

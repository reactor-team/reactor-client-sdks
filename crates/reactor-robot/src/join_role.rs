//! The role a client plays in a robot session, and the commands it may send.
//!
//! Every connection of a robot policy's session plays one role. A client takes
//! its role with the built-in `join` command, and the model answers with
//! `joined`: the role, whether it drives the policy, and the commands that
//! role may send, by name:
//!
//! ```text
//! {"type": "join",   "data": {"role": "robot"}}
//! {"type": "joined", "data": {"role": "robot", "step": true, "commands": ["observe", ...],
//!                              "history": 1, "period_us": null}}
//! ```
//!
//! A [`Robot`](crate::Robot) joins as [`ROBOT_ROLE`] and an
//! [`Operator`](crate::Operator) as [`OPERATOR_ROLE`] by default, each as soon
//! as it is connected; [`RobotConfig::role`](crate::RobotConfig::role) and
//! [`OperatorConfig::role`](crate::OperatorConfig::role) name another role of
//! the model's. What tells the two apart is `joined.step`, not the role's
//! name: a robot's role must step the policy, and an operator's must not.
//! Each then sends only the commands its `joined` listed: any other is refused
//! before it leaves, with [`CommandError::NotAllowed`], rather than by the
//! model.

use reactor_core::error::CoreError;
use std::sync::Mutex;

use reactor_core::reactor::Reactor;
use reactor_core::state::ReactorStatus;
use serde_json::{json, Value};

use crate::actions::as_integer;

/// The built-in command a client takes its role with.
pub const JOIN: &str = "join";

/// The message the model answers `join` with.
pub const JOINED: &str = "joined";

/// The role of the robot itself: it sends the camera frames and the stamped
/// state.
pub const ROBOT_ROLE: &str = "robot";

/// The role of anyone else on the session: a viewer, a teleoperator, an
/// evaluation script.
pub const OPERATOR_ROLE: &str = "operator";

/// The model's answer to `join`: the role the client plays, and what it may
/// send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joined {
    /// The role the client plays from now on.
    pub role: String,
    /// Whether the role drives the policy: sends the robot's captures and its
    /// `observe` state.
    pub step: bool,
    /// The commands the role may send, by name, in the order of the model's
    /// contract. The model refuses any other.
    pub commands: Vec<String>,
    /// How many instants the model's observation holds, the capture's own
    /// included, one [`Joined::period_us`] apart: 1 for a model that reads
    /// only the newest capture, or one too old to say.
    pub history: usize,
    /// The model's period in microseconds, `1 / fps`, which spaces the
    /// instants of its history; `None` for a model that declares no fps, or
    /// one too old to say.
    pub period_us: Option<i64>,
}

impl Joined {
    /// Reads `joined` out of the reply to `join`, `{"type": "joined", "data":
    /// {...}}`.
    ///
    /// # Errors
    ///
    /// [`JoinError::Malformed`] when the reply is missing, is another message,
    /// or lacks `role`, `step` or `commands`, or one of them has the wrong
    /// type, or when `history` is not a positive integer or `period_us` is
    /// neither null nor a positive integer. A reply without `history` or
    /// `period_us`, from an older model, reads as a history of 1 and no
    /// period.
    pub fn parse(reply: Option<&Value>) -> Result<Joined, JoinError> {
        let malformed = |why: String| JoinError::Malformed(why);
        let reply = reply.ok_or_else(|| malformed("join got no reply".into()))?;
        let kind = reply.get("type").and_then(Value::as_str);
        if kind != Some(JOINED) {
            return Err(malformed(format!(
                "join was answered with {kind:?}, not {JOINED:?}"
            )));
        }
        let data = reply
            .get("data")
            .and_then(Value::as_object)
            .ok_or_else(|| malformed("joined carries no data".into()))?;
        let role = data
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| malformed("joined needs role, a string".into()))?;
        let step = data
            .get("step")
            .and_then(Value::as_bool)
            .ok_or_else(|| malformed("joined needs step, a boolean".into()))?;
        let commands = data
            .get("commands")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                malformed("joined needs commands, a list of names; the model is too old".into())
            })?
            .iter()
            .map(|c| c.as_str().map(str::to_string))
            .collect::<Option<Vec<String>>>()
            .ok_or_else(|| malformed("joined commands must all be strings".into()))?;
        // Whole numbers may arrive as JSON floats (`1.0`): the reply crosses
        // the wire as a protobuf Struct, whose numbers are all doubles.
        let history = match data.get("history") {
            None => 1,
            Some(history) => as_integer(history)
                .filter(|h| *h >= 1)
                .and_then(|h| usize::try_from(h).ok())
                .ok_or_else(|| {
                    malformed(format!("joined history must be 1 or more, not {history}"))
                })?,
        };
        let period_us = match data.get("period_us") {
            None | Some(Value::Null) => None,
            Some(period) => Some(as_integer(period).filter(|p| *p > 0).ok_or_else(|| {
                malformed(format!(
                    "joined period_us must be null or above 0, not {period}"
                ))
            })?),
        };
        Ok(Joined {
            role: role.to_string(),
            step,
            commands,
            history,
            period_us,
        })
    }

    /// Whether the role may send `command`.
    pub fn allows(&self, command: &str) -> bool {
        self.commands.iter().any(|c| c == command)
    }

    /// The commands the client may send after it joined, in the order of
    /// the model's list: all of [`Joined::commands`] but `join`, which the
    /// client sends once, to take its role.
    pub fn sendable(&self) -> Vec<String> {
        self.commands
            .iter()
            .filter(|c| c.as_str() != JOIN)
            .cloned()
            .collect()
    }
}

/// Why a client could not take its role.
#[derive(Debug, thiserror::Error)]
pub enum JoinError {
    /// The role to join as is the empty string. Checked before the client
    /// connects, so nothing reaches the session.
    #[error("the role must not be empty")]
    EmptyRole,
    /// The model refused `join`, or the request failed: a model that is no
    /// robot policy has no `join` command, and one whose roles do not include
    /// the role asked for refuses it with `unknown_role`.
    #[error("join failed: {0}")]
    Core(#[from] CoreError),
    /// The model's answer was not a `joined` this SDK can read.
    #[error("joined is malformed: {0}")]
    Malformed(String),
    /// The model gave the client another role than the one it asked for.
    #[error("joined as {got:?}, not as {wanted:?}")]
    WrongRole {
        /// The role asked for.
        wanted: String,
        /// The role the model gave.
        got: String,
    },
    /// A robot joined, but its role may not step the policy: `joined` said
    /// `step: false`, so no capture would ever drive it.
    #[error("joined as {role:?}, but role {role:?} may not step the policy, and a robot must")]
    CannotStep {
        /// The role the model gave.
        role: String,
    },
    /// An operator joined, but its role steps the policy: `joined` said
    /// `step: true`, which is the robot's part, not an operator's.
    #[error("joined as {role:?}, but role {role:?} steps the policy, and an operator must not")]
    MustNotStep {
        /// The role the model gave.
        role: String,
    },
}

/// Why a command was not sent.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    /// Before the client joined, or once its session is gone.
    #[error("not connected")]
    NotConnected,
    /// The client's role may not send the command: its `joined` did not list
    /// it. Nothing was sent.
    #[error("role {role:?} may not send {command:?}; it may send {allowed:?}")]
    NotAllowed {
        /// The command asked for.
        command: String,
        /// The client's role.
        role: String,
        /// The commands the role may send.
        allowed: Vec<String>,
    },
    /// The command was sent and the request failed, or the model refused it.
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// Sends `join` as `role` on `reactor`'s session and reads the answer.
///
/// `steps` is what the client needs of the role: `true` for a robot, whose
/// role must step the policy, `false` for an operator, whose role must not.
///
/// # Errors
///
/// See [`JoinError`].
/// Refuses a role no model can grant: the empty string.
///
/// [`Robot::connect`](crate::Robot::connect) and
/// [`Operator::connect`](crate::Operator::connect) call it before they
/// connect, so a client configured with an empty role fails at once, and
/// sends no `join` with an empty role to the model.
///
/// # Errors
///
/// [`JoinError::EmptyRole`] when `role` is empty.
pub fn validate_role(role: &str) -> Result<(), JoinError> {
    if role.is_empty() {
        return Err(JoinError::EmptyRole);
    }
    Ok(())
}

pub(crate) async fn join(reactor: &Reactor, role: &str, steps: bool) -> Result<Joined, JoinError> {
    let reply = reactor
        .send_command(JOIN, json!({ "role": role }), None)
        .await?;
    check(Joined::parse(reply.as_ref())?, role, steps)
}

/// Accepts `joined` as the answer to a `join` as `role` by a client that
/// steps the policy (`steps`) or does not.
///
/// The check is on `joined.step`, never on the role's name: a model may name
/// its roles as it likes.
fn check(joined: Joined, role: &str, steps: bool) -> Result<Joined, JoinError> {
    if joined.role != role {
        return Err(JoinError::WrongRole {
            wanted: role.to_string(),
            got: joined.role,
        });
    }
    match (steps, joined.step) {
        (true, false) => Err(JoinError::CannotStep { role: joined.role }),
        (false, true) => Err(JoinError::MustNotStep { role: joined.role }),
        _ => Ok(joined),
    }
}

/// The `joined` a client holds in `cached`, while `reactor`'s session is
/// ready. Once it is not, whether the client disconnected or lost its
/// transport, the role is forgotten: the session that granted it is gone.
pub(crate) fn current(reactor: &Reactor, cached: &Mutex<Option<Joined>>) -> Option<Joined> {
    let mut cached = cached.lock().unwrap();
    if reactor.status() != ReactorStatus::Ready {
        cached.take();
    }
    cached.clone()
}

/// Sends `command` with `data` on `reactor`'s session, if `joined` lists it,
/// and returns the model's reply, if any.
///
/// `join` itself is never sent again: a client keeps the role it connected
/// with.
///
/// # Errors
///
/// See [`CommandError`].
pub(crate) async fn send_allowed(
    reactor: &Reactor,
    joined: Option<Joined>,
    command: &str,
    data: Value,
) -> Result<Option<Value>, CommandError> {
    let joined = joined.ok_or(CommandError::NotConnected)?;
    if command == JOIN || !joined.allows(command) {
        return Err(CommandError::NotAllowed {
            command: command.to_string(),
            allowed: joined.sendable(),
            role: joined.role,
        });
    }
    Ok(reactor.send_command(command, data, None).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(data: Value) -> Value {
        json!({"type": "joined", "data": data})
    }

    #[test]
    fn reads_the_role_its_step_and_its_commands_in_order() {
        let joined = Joined::parse(Some(&reply(json!({
            "role": "operator",
            "step": false,
            "commands": ["set_task", "join", "get_robot_status"],
        }))))
        .unwrap();
        assert_eq!(joined.role, "operator");
        assert!(!joined.step);
        assert_eq!(joined.commands, ["set_task", "join", "get_robot_status"]);
        // `join` is sent once, to take the role: the client may not send it again.
        assert_eq!(joined.sendable(), ["set_task", "get_robot_status"]);
        assert!(joined.allows("set_task"));
        assert!(!joined.allows("observe"));
        // An older model says nothing of its history.
        assert_eq!((joined.history, joined.period_us), (1, None));
    }

    #[test]
    fn reads_the_models_history_and_period() {
        let joined = Joined::parse(Some(&reply(json!({
            "role": "robot",
            "step": true,
            "commands": [],
            "history": 4,
            "period_us": 66_667,
        }))))
        .unwrap();
        assert_eq!((joined.history, joined.period_us), (4, Some(66_667)));
        let no_fps = Joined::parse(Some(&reply(json!({
            "role": "robot",
            "step": true,
            "commands": [],
            "history": 1,
            "period_us": null,
        }))))
        .unwrap();
        assert_eq!((no_fps.history, no_fps.period_us), (1, None));
    }

    #[test]
    fn reads_a_history_and_period_that_arrive_as_whole_floats() {
        // As a runtime's reply arrives: every number a double.
        let joined = Joined::parse(Some(&reply(json!({
            "role": "robot",
            "step": true,
            "commands": [],
            "history": 4.0,
            "period_us": 66_667.0,
        }))))
        .unwrap();
        assert_eq!((joined.history, joined.period_us), (4, Some(66_667)));
    }

    #[test]
    fn an_answer_without_commands_or_of_another_shape_is_malformed() {
        let cases = [
            None,
            Some(json!({"type": "robot_status", "data": {}})),
            Some(json!({"type": "joined"})),
            Some(reply(json!({"step": true, "commands": []}))),
            Some(reply(json!({"role": "robot", "commands": []}))),
            Some(reply(json!({"role": "robot", "step": true}))),
            Some(reply(
                json!({"role": "robot", "step": true, "commands": [1]}),
            )),
            Some(reply(
                json!({"role": "robot", "step": true, "commands": [], "history": 0}),
            )),
            Some(reply(
                json!({"role": "robot", "step": true, "commands": [], "history": "4"}),
            )),
            Some(reply(
                json!({"role": "robot", "step": true, "commands": [], "period_us": 0}),
            )),
            Some(reply(
                json!({"role": "robot", "step": true, "commands": [], "period_us": 1.5}),
            )),
        ];
        for case in cases {
            assert!(
                matches!(Joined::parse(case.as_ref()), Err(JoinError::Malformed(_))),
                "{case:?}"
            );
        }
    }

    fn joined(role: &str, step: bool) -> Joined {
        Joined::parse(Some(&reply(
            json!({"role": role, "step": step, "commands": []}),
        )))
        .unwrap()
    }

    #[test]
    fn only_the_empty_role_is_refused_before_joining() {
        assert!(matches!(validate_role(""), Err(JoinError::EmptyRole)));
        for role in [ROBOT_ROLE, OPERATOR_ROLE, "arm_left", " "] {
            assert!(validate_role(role).is_ok(), "{role:?}");
        }
    }

    #[test]
    fn a_robot_takes_any_role_that_steps_the_policy() {
        assert!(check(joined(ROBOT_ROLE, true), ROBOT_ROLE, true).is_ok());
        let custom = check(joined("arm_left", true), "arm_left", true).unwrap();
        assert_eq!((custom.role.as_str(), custom.step), ("arm_left", true));
    }

    #[test]
    fn an_operator_takes_any_role_that_does_not_step_the_policy() {
        assert!(check(joined(OPERATOR_ROLE, false), OPERATOR_ROLE, false).is_ok());
        let custom = check(joined("viewer", false), "viewer", false).unwrap();
        assert_eq!((custom.role.as_str(), custom.step), ("viewer", false));
    }

    #[test]
    fn a_robot_refuses_a_role_that_may_not_step_and_names_it() {
        // The role's name does not count: "robot" that may not step is refused,
        // as is a custom one.
        for role in [ROBOT_ROLE, "arm_left"] {
            let error = check(joined(role, false), role, true).unwrap_err();
            assert!(
                matches!(&error, JoinError::CannotStep { role: r } if r == role),
                "{error:?}"
            );
            let message = error.to_string();
            assert!(
                message.contains(role) && message.contains("may not step"),
                "{message}"
            );
        }
    }

    #[test]
    fn an_operator_refuses_a_role_that_steps_and_names_it() {
        // An operator that asks for "robot" and gets a role that steps is
        // refused for the step, not for the name.
        for role in [OPERATOR_ROLE, "teleop", ROBOT_ROLE] {
            let error = check(joined(role, true), role, false).unwrap_err();
            assert!(
                matches!(&error, JoinError::MustNotStep { role: r } if r == role),
                "{error:?}"
            );
            let message = error.to_string();
            assert!(
                message.contains(role) && message.contains("steps the policy"),
                "{message}"
            );
        }
    }

    #[test]
    fn another_role_than_the_one_asked_for_is_refused_first() {
        let error = check(joined("operator", true), "arm_left", true).unwrap_err();
        assert!(
            matches!(&error, JoinError::WrongRole { wanted, got } if wanted == "arm_left" && got == "operator"),
            "{error:?}"
        );
    }
}

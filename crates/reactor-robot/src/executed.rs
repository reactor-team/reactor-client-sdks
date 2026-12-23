//! Telling the model how much of a chunk the robot played: the `executed`
//! message.
//!
//! Once the robot is done with a chunk, it reports the step of that chunk and
//! how many of its rows it played, on the data channel:
//!
//! ```text
//! {"type": "executed", "data": {"step": 12, "rows": 8}}
//! ```
//!
//! `rows` counts the rows the robot played, not the rows it received: a row
//! skipped because its time had passed, one dropped because a newer chunk
//! replaced its own, and one whose callback failed or panicked are not
//! counted. A model whose policy steps on the robot's report (`trigger =
//! "executed"`) waits for it before it takes its next observation, and reads
//! the rows on that observation; any other model reads the rows and never
//! waits. The model
//! counts a report only for the newest chunk it sent, and ignores one for any
//! other step.
//!
//! A robot that plays its chunks with [`Robot::execute`](crate::Robot::execute)
//! reports each one as soon as every row of it was reached, with
//! [`RobotConfig::auto_executed`](crate::RobotConfig::auto_executed) on, the
//! default. A chunk replaced by a newer one before its end is never reported:
//! the model already sent the newer one, and would ignore it. A robot that
//! plays its chunks itself reports with
//! [`Robot::executed`](crate::Robot::executed).

use reactor_core::data::encode_notification;
use reactor_core::error::CoreError;
use reactor_core::messaging::build_command_payload;
use reactor_core::SharedPeer;
use serde_json::{json, Value};

use crate::join_role::Joined;

/// The built-in command a robot reports the rows it played of a chunk with.
pub const EXECUTED: &str = "executed";

/// What the robot played of one chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutedReport {
    /// The step of the `actions` message whose chunk was played.
    pub step: u64,
    /// How many rows of the chunk the robot played: late, replaced and
    /// failed rows are not counted.
    pub rows: usize,
}

impl ExecutedReport {
    /// The report as the data of the `executed` message, `{step, rows}`.
    pub fn data(&self) -> Value {
        json!({"step": self.step, "rows": self.rows})
    }
}

/// Why an `executed` report was not sent.
#[derive(Debug, thiserror::Error)]
pub enum ExecutedError {
    /// Before the robot joined its session, or once it disconnected.
    #[error("not connected")]
    NotConnected,
    /// No chunk reached the robot yet in this session, so there is no step
    /// to report on.
    #[error("no actions reached the robot yet in this session: there is no step to report")]
    NoActions,
    /// The robot plays its chunks with [`Robot::execute`](crate::Robot::execute),
    /// which reports each one already
    /// ([`RobotConfig::auto_executed`](crate::RobotConfig::auto_executed) is
    /// on). A second report of the same chunk could contradict the first, so
    /// none is sent.
    #[error(
        "execute() plays this robot's chunks and reports them already: \
         call executed() only for chunks the robot plays itself, without execute()"
    )]
    ExecuteReports,
    /// The robot's role may not send `executed`: the model is not one that
    /// takes the report. Nothing was sent.
    #[error("role {role:?} may not send {EXECUTED:?}; it may send {allowed:?}")]
    NotAllowed {
        /// The robot's role.
        role: String,
        /// The commands the role may send.
        allowed: Vec<String>,
    },
    /// The data channel refused the message.
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// Sends `report` on `peer`'s data channel as an `executed` notification,
/// when `joined` lets the robot send it. Never waits for the model.
///
/// # Errors
///
/// [`ExecutedError::NotConnected`] without `joined`,
/// [`ExecutedError::NotAllowed`] when `joined` does not list `executed`, and
/// [`ExecutedError::Core`] when the data channel refused it.
pub(crate) fn send_executed(
    peer: &SharedPeer,
    joined: Option<&Joined>,
    report: ExecutedReport,
) -> Result<(), ExecutedError> {
    let joined = joined.ok_or(ExecutedError::NotConnected)?;
    if !joined.allows(EXECUTED) {
        return Err(ExecutedError::NotAllowed {
            role: joined.role.clone(),
            allowed: joined.commands.clone(),
        });
    }
    let payload = build_command_payload(EXECUTED, report.data(), None)?;
    peer.send_data(&encode_notification(payload), true)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_is_its_step_and_its_rows() {
        let report = ExecutedReport { step: 12, rows: 8 };
        assert_eq!(report.data(), json!({"step": 12, "rows": 8}));
    }
}

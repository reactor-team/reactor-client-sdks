//! The C view of the policy's [`Actions`]: the [`ReactorRobotActions`] a
//! callback receives, and the storage its pointers point into.

use std::ffi::CString;
use std::os::raw::{c_char, c_int};

use reactor_robot::Actions;

use super::ReactorRobotActions;

/// The C view of `actions`, with the storage its pointers point into.
pub(crate) struct ActionsView {
    names: Option<(Vec<CString>, Vec<*const c_char>)>,
    extra: CString,
}

impl ActionsView {
    pub(crate) fn new(actions: &Actions) -> ActionsView {
        let names = actions.names.as_ref().map(|names| {
            let owned: Vec<CString> = names
                .iter()
                // The parser refuses a name holding a NUL, so every name converts.
                .map(|n| CString::new(n.as_str()).unwrap_or_default())
                .collect();
            let pointers = owned.iter().map(|n| n.as_ptr()).collect();
            (owned, pointers)
        });
        let extra = serde_json::Value::Object(actions.extra.clone()).to_string();
        ActionsView {
            names,
            extra: CString::new(extra).unwrap_or_default(),
        }
    }

    pub(crate) fn raw(&self, actions: &Actions) -> ReactorRobotActions {
        ReactorRobotActions {
            step: actions.step,
            capture_time_us: actions.capture_time_us,
            chunk: actions.chunk.as_slice().as_ptr(),
            rows: actions.chunk.rows(),
            columns: actions.chunk.columns(),
            dt_ms: actions.dt_ms,
            names: self
                .names
                .as_ref()
                .map_or(std::ptr::null(), |(_, pointers)| pointers.as_ptr()),
            extra_json: self.extra.as_ptr(),
            generate_ms: actions.generate_ms,
            observation_age_ms: actions.observation_age_ms,
            episode_id: actions.episode_id.unwrap_or(0),
            capture_to_action_ms: actions.capture_to_action_ms.unwrap_or(0.0),
            has_capture_to_action_ms: c_int::from(actions.capture_to_action_ms.is_some()),
        }
    }
}

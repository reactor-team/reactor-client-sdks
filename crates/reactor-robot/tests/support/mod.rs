//! What every in-process runtime of these tests shares: the answer a robot
//! policy gives to `join`.

use futures::channel::mpsc::UnboundedSender;
use prost::Message as _;
use reactor_core::peer::PeerEvent;
use reactor_core::protocol::wire::struct_convert::{struct_to_value, value_to_struct};
use reactor_core::protocol::wire::v1::common::MessageKind;
use reactor_core::protocol::wire::v1::data::{
    data_client_message, data_server_message, DataClientMessage, DataServerMessage,
};
use reactor_core::protocol::wire::v1::model::ModelMessage;
use serde_json::{json, Value};

/// The commands a robot policy lets `role` send, as its `joined` lists them.
pub fn commands_of(role: &str) -> Vec<&'static str> {
    match role {
        "robot" => vec!["join", "observe", "get_robot_status"],
        _ => vec!["join", "get_robot_status"],
    }
}

/// Answers `payload`, a message the client sent on the data channel, with
/// `joined` when it is a `join` request, as a robot policy does: the role
/// asked for, and the commands [`commands_of`] lists for it. Returns whether
/// it was one.
#[allow(
    dead_code,
    reason = "each test crate uses either this or answer_join_with"
)]
pub fn answer_join(events: &UnboundedSender<PeerEvent>, payload: &[u8]) -> bool {
    answer_join_with(events, payload, commands_of)
}

/// [`answer_join`], with the commands each role may send taken from
/// `commands`.
#[allow(dead_code, reason = "each test crate uses either this or answer_join")]
pub fn answer_join_with(
    events: &UnboundedSender<PeerEvent>,
    payload: &[u8],
    commands: impl Fn(&str) -> Vec<&'static str>,
) -> bool {
    let Ok(message) = DataClientMessage::decode(payload) else {
        return false;
    };
    let Some(data_client_message::Payload::Command(command)) = message.payload else {
        return false;
    };
    if command.r#type != "join" {
        return false;
    }
    let data = command.data.map(struct_to_value).unwrap_or(Value::Null);
    let role = data["role"].as_str().unwrap_or_default().to_string();
    let joined = json!({
        "role": role,
        "step": role == "robot",
        "commands": commands(&role),
    });
    reply(events, &message.request_id, "joined", joined);
    true
}

/// Sends the model message `kind` with `data` as the response to the request
/// `request_id`.
pub fn reply(events: &UnboundedSender<PeerEvent>, request_id: &str, kind: &str, data: Value) {
    let encoded = DataServerMessage {
        request_id: request_id.to_string(),
        kind: MessageKind::Response as i32,
        payload: Some(data_server_message::Payload::Message(ModelMessage {
            r#type: kind.into(),
            data: value_to_struct(data),
        })),
    }
    .encode_to_vec();
    let _ = events.unbounded_send(PeerEvent::DataChannelMessage(encoded));
}

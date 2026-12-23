//! Request hints for a model that takes no system message after the first
//! user turn (S074).

use simulacra_types::Message;

/// The history without any hint, and the hint this request carries, if any.
/// A hint applies only while nothing follows it.
pub(crate) fn split(messages: &[Message]) -> (Vec<Message>, Option<&str>) {
    let current = messages
        .last()
        .filter(|message| message.is_request_hint())
        .map(|message| message.content.as_str());
    let history = messages
        .iter()
        .filter(|message| !message.is_request_hint())
        .cloned()
        .collect();
    (history, current)
}

/// A hint sent as user text. The label tells the model a person did not write it.
pub(crate) fn as_user_text(hint: &str) -> String {
    format!("[Note from the agent runtime for this step only, not from the user]\n{hint}")
}

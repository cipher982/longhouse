//! The transcript event id a Longhouse send gets when the provider lets the
//! sender choose its row's id.
//!
//! Claude Code's stream-json input takes a `uuid` on a user message and writes
//! the row with it (it also skips a message whose uuid its transcript already
//! holds), and Longhouse's Claude parser makes a user row's event id its
//! `uuid`. So a Console send whose row carries [`input_event_id`] is linked to
//! its receipt by that id alone: the Runtime Host derives the same id from the
//! receipt (`server/zerg/services/session_input_links.py`, `input_event_id`).
//! Both sides must derive it the same way.

use uuid::Uuid;

/// `uuid5(URL, "longhouse:input:<session>:<client_request_id>")`: unique per
/// send, since a client request id is unique within its session.
pub fn input_event_id(session_id: &str, client_request_id: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!(
            "longhouse:input:{}:{client_request_id}",
            session_id.trim().to_ascii_lowercase()
        )
        .as_bytes(),
    )
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_id_is_the_one_the_runtime_host_derives() {
        // The same value is pinned in server/tests_lite/test_session_input_links.py.
        assert_eq!(
            input_event_id("8F2C0A51-7D3E-4B9A-9C61-2E4F5A6B7C8D", "req-1"),
            input_event_id("8f2c0a51-7d3e-4b9a-9c61-2e4f5a6b7c8d", "req-1"),
        );
        assert_eq!(
            input_event_id("8f2c0a51-7d3e-4b9a-9c61-2e4f5a6b7c8d", "req-1"),
            "ad4f4608-ba88-5f02-8b39-76f18a763742",
        );
    }
}

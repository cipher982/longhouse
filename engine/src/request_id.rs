//! One request id per outbound request to the Runtime Host.
//!
//! The server accepts `X-Longhouse-Request-Id` (bounded length, safe charset),
//! echoes it on the response and stamps it on every log line it and catalogd
//! write for that request, so one id follows an engine call through the API
//! into catalogd. The id is a UUIDv7, so ids sort by time.

use reqwest::RequestBuilder;
use uuid::Uuid;

pub const REQUEST_ID_HEADER: &str = "X-Longhouse-Request-Id";

/// A fresh UUIDv7 in canonical hyphenated form (36 chars, `[0-9a-f-]`).
pub fn mint() -> String {
    Uuid::now_v7().to_string()
}

/// Mint an id, send it as `X-Longhouse-Request-Id` and log it with the target.
///
/// Debug level: ingest and heartbeat requests are high frequency. A request
/// that fails still carries its id server side, so the id is findable there.
/// Retries of one logical request should reuse the builder this returns.
pub fn tag(request: RequestBuilder, target: &str) -> RequestBuilder {
    let id = mint();
    tracing::debug!(request_id = %id, target_url = target, "outbound request");
    request.header(REQUEST_ID_HEADER, id)
}

/// `builder.tag_request("target")` for use mid-chain.
pub trait TagRequest {
    fn tag_request(self, target: &str) -> Self;
}

impl TagRequest for RequestBuilder {
    fn tag_request(self, target: &str) -> Self {
        tag(self, target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minted_ids_are_uuid_v7_and_unique() {
        let first = mint();
        let second = mint();
        assert_ne!(first, second);
        let parsed = Uuid::parse_str(&first).expect("uuid");
        assert_eq!(parsed.get_version_num(), 7);
        assert_eq!(first.len(), 36);
    }

    #[test]
    fn tag_puts_a_fresh_id_in_the_header_of_each_request() {
        let client = reqwest::Client::new();
        let ids: Vec<String> = (0..2)
            .map(|_| {
                let request = tag(client.get("http://127.0.0.1:1/x"), "/x")
                    .build()
                    .expect("build");
                request
                    .headers()
                    .get(REQUEST_ID_HEADER)
                    .expect("header present")
                    .to_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_ne!(ids[0], ids[1]);
        assert!(ids
            .iter()
            .all(|id| id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')));
    }
}

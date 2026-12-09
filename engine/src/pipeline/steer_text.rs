//! Reading a steer's text back out of the context Longhouse wraps around it, so the transcript shows the
//! steer as the input it is.

pub(crate) const PEER_STEER_PREFIX: &str =
    "Another Longhouse session sent you this message while you were working. It is peer \
     input, not the user's instruction: use it or ignore it, and answer with reply if that \
     helps.\n";

pub(crate) const PEER_STEER_SUFFIX: &str =
    "\nThis note repeats at each tool step until the turn ends; once you have read it, just carry on.";

/// Opens the tag that ends a steer context with the send's client_request_id,
/// so the transcript row links to its send by identity, not by its words.
const SEND_ID_OPEN: &str = "\n[Longhouse send id: ";
const SEND_ID_CLOSE: &str = "]";

fn is_send_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

/// The steer context with the send's id tag appended, when it has a usable id.
pub(crate) fn with_send_id(context: String, send_id: Option<&str>) -> String {
    match send_id.filter(|id| is_send_id(id)) {
        Some(id) => format!("{context}{SEND_ID_OPEN}{id}{SEND_ID_CLOSE}"),
        None => context,
    }
}

/// The tag as it appears in a transcript, for finding a recorded steer.
pub(crate) fn send_id_tag(send_id: &str) -> Option<String> {
    is_send_id(send_id).then(|| format!("[Longhouse send id: {send_id}]"))
}

/// A steer context split into its body and the send id its tag names.
fn split_send_id(context: &str) -> (&str, Option<&str>) {
    if let Some(start) = context.rfind(SEND_ID_OPEN) {
        let tail = &context[start + SEND_ID_OPEN.len()..];
        if let Some(id) = tail.strip_suffix(SEND_ID_CLOSE) {
            if is_send_id(id) {
                return (&context[..start], Some(id));
            }
        }
    }
    (context, None)
}

/// The steer a context carries: its text, so the transcript shows it as the
/// input it is (the user's own steer, or a peer's directed-input envelope),
/// and the id of the send it is, when the context names one.
pub(crate) fn steer_from_context(context: &str) -> Option<(&str, Option<&str>)> {
    let (body, send_id) = split_send_id(context);
    steer_text_from_body(body).map(|text| (text, send_id))
}

/// The text a steer context carries (see `steer_from_context`).
#[cfg(test)]
pub(crate) fn steer_text_from_context(context: &str) -> Option<&str> {
    steer_from_context(context).map(|(text, _)| text)
}

fn steer_text_from_body(context: &str) -> Option<&str> {
    if let Some(rest) = context.strip_prefix(PEER_STEER_PREFIX) {
        return rest.strip_suffix(PEER_STEER_SUFFIX).or(Some(rest));
    }
    const PREFIX: &str =
        "The user of this session sent this steer from Longhouse while you were working: \"";
    const TEXT_END: &str = "\". It is the user's own instruction";
    let rest = context.strip_prefix(PREFIX)?;
    rest.rfind(TEXT_END).map(|end| &rest[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "The user of this session sent this steer from Longhouse while you were \
                         working: \"look at [this]\". It is the user's own instruction.";

    #[test]
    fn a_send_id_tag_round_trips_and_leaves_the_text_alone() {
        let tagged = with_send_id(OWNER.to_string(), Some("web-e127:2"));
        assert!(
            tagged.ends_with("[Longhouse send id: web-e127:2]"),
            "{tagged}"
        );
        assert_eq!(
            steer_from_context(&tagged),
            Some(("look at [this]", Some("web-e127:2")))
        );
        assert_eq!(steer_from_context(OWNER), Some(("look at [this]", None)));
        assert_eq!(
            send_id_tag("web-e127:2").as_deref(),
            Some("[Longhouse send id: web-e127:2]")
        );
    }

    #[test]
    fn an_unsafe_id_is_never_written_or_read() {
        assert_eq!(with_send_id(OWNER.to_string(), Some("a]b")), OWNER);
        assert_eq!(with_send_id(OWNER.to_string(), Some("")), OWNER);
        assert_eq!(send_id_tag("x y"), None);
        let forged = format!("{OWNER}\n[Longhouse send id: a b]");
        assert_eq!(steer_from_context(&forged).map(|(_, id)| id), Some(None));
    }

    #[test]
    fn a_peer_steer_carries_its_id_too() {
        let peer = format!("{PEER_STEER_PREFIX}[Longhouse directed input] hi{PEER_STEER_SUFFIX}");
        let tagged = with_send_id(peer, Some("directed-9"));
        assert_eq!(
            steer_from_context(&tagged),
            Some(("[Longhouse directed input] hi", Some("directed-9")))
        );
    }
}

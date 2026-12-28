//! Stable message fingerprints and snapshot hashes.
//!
//! The baseline and fingerprinting approach was inspired by
//! https://github.com/johklo/moltbot. This implementation is original and scoped
//! to bounded local state; see THIRD_PARTY_NOTICES.md.
//!
//! The hashed bytes must stay identical to the Python edition: compact JSON with
//! sorted keys and unescaped Unicode. Struct fields below are therefore declared
//! in alphabetical order.

use serde::Serialize;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::models::Message;
use crate::text::{normalize_newlines, rstrip, strip};

/// Number of trailing messages that identify a transcript.
pub const TAIL_LIMIT: usize = 20;

pub fn sha256_hex(value: &[u8]) -> String {
    Sha256::digest(value)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn normalized(value: &str) -> String {
    let composed: String = normalize_newlines(value).nfc().collect();
    let lines: Vec<&str> = composed.split('\n').map(rstrip).collect();
    strip(&lines.join("\n")).to_owned()
}

fn json_hash(payload: &impl Serialize) -> String {
    sha256_hex(&serde_json::to_vec(payload).expect("fingerprint payload is plain strings"))
}

pub fn message_digest(message: &Message) -> String {
    #[derive(Serialize)]
    struct Payload<'a> {
        kind: &'a str,
        sender: String,
        text: String,
        time: String,
    }
    json_hash(&Payload {
        kind: message.kind,
        sender: normalized(&message.sender),
        text: normalized(&message.text),
        time: normalized(&message.time),
    })
}

pub fn tail(messages: &[Message]) -> &[Message] {
    &messages[messages.len().saturating_sub(TAIL_LIMIT)..]
}

pub fn tail_digests(messages: &[Message]) -> Vec<String> {
    tail(messages).iter().map(message_digest).collect()
}

/// `room_id` is always ASCII, so Python's escaped and unescaped JSON agree.
pub fn snapshot_fingerprint(room_id: &str, messages: &[Message]) -> String {
    #[derive(Serialize)]
    struct Payload<'a> {
        room_id: &'a str,
        tail: Vec<String>,
    }
    json_hash(&Payload {
        room_id,
        tail: tail_digests(messages),
    })
}

pub fn text_hash(text: &str) -> String {
    sha256_hex(normalized(text).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_fingerprint_is_normalized() {
        let composed = Message::text("상대", "오전 1:00", "café");
        let decomposed = Message::text("상대", "오전 1:00", "cafe\u{301}");
        assert_eq!(message_digest(&composed), message_digest(&decomposed));
    }

    #[test]
    fn snapshot_fingerprint_is_room_scoped() {
        let messages = [Message::text("상대", "10:00", "안녕")];
        assert_ne!(
            snapshot_fingerprint("room-a", &messages),
            snapshot_fingerprint("room-b", &messages)
        );
    }

    #[test]
    fn fingerprint_matches_the_python_edition() {
        // Produced by hermes_kakao_mcp.fingerprint 0.1.0.
        let messages = [Message::text("상대", "10:00", "안녕")];
        assert_eq!(
            snapshot_fingerprint("self-test", &messages),
            "a66d1039b6e29bf93dbac8986f82e09a98cf8a6a9aa1e2fc7914c73da8c82500"
        );
    }
}

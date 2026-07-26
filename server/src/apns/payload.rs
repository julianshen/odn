//! The §7.5 alert+data hybrid push payload, built per delivery+message.
//!
//! Wire shape (serialized with [`serde_json`]):
//!
//! ```json
//! {
//!   "aps": {
//!     "alert": { "title": "<sender_handle>", "body": "<message body or preview>" },
//!     "sound": "default",
//!     "mutable-content": 1
//!   },
//!   "m": {
//!     "message_id": "<uuid>",
//!     "conversation_id": "<uuid>",
//!     "seq": 42,
//!     "sender_handle": "<handle>",
//!     "sent_at": 1710000000,
//!     "truncated": false
//!   }
//! }
//! ```
//!
//! `mutable-content: 1` launches the client's Notification Service Extension
//! so the message is stored at receipt (§8.1). The custom `m` object carries
//! exactly the coordinates the NSE needs to store or refetch the message —
//! `message_id` for dedup (§4.2), `seq` for gap detection (§4.3) and for the
//! §8.2 refetch when the body was truncated.
//!
//! APNs caps a push payload at [`APNS_PAYLOAD_LIMIT`] bytes (§7.5). When the
//! full body would exceed it, [`build_payload`] sets `m.truncated = true`
//! and shortens the alert body to a preview (the §8.2 hook: the NSE then
//! refetches the full body by `message_id`/`seq`). Truncation is
//! deterministic — same inputs, same bytes — and never splits a UTF-8 code
//! point.

use serde::Serialize;
use uuid::Uuid;

use crate::store::{Delivery, Message};

/// The APNs payload size limit (spec §7.5): 4 KB, measured on the
/// serialized JSON body.
pub const APNS_PAYLOAD_LIMIT: usize = 4096;

/// The default notification sound (§7.5 `aps.sound`). Task 15 adds
/// per-conversation tones; until then every payload carries this value.
pub const DEFAULT_SOUND: &str = "default";

/// One §7.5 push payload. Serialize with [`serde_json::to_vec`] for the
/// wire (field names match the wire shape; `mutable_content` is renamed to
/// `mutable-content`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PushPayload {
    pub aps: Aps,
    pub m: M,
}

/// The reserved `aps` object: display fields plus the NSE trigger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Aps {
    pub alert: Alert,
    /// Notification sound name (§7.5); [`DEFAULT_SOUND`] until Task 15 adds
    /// per-conversation tones.
    pub sound: String,
    /// Always 1: launches the Notification Service Extension before display
    /// (§7.4/§8.1).
    #[serde(rename = "mutable-content")]
    pub mutable_content: u8,
}

/// The user-visible alert fields (§7.5). `title` is the sender's handle;
/// `body` is the message body or — when truncated — its preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Alert {
    pub title: String,
    pub body: String,
}

/// The app's custom data object (§7.5 `m`): the coordinates the NSE needs
/// to store or refetch the message without any extra round-trip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct M {
    pub message_id: Uuid,
    pub conversation_id: Uuid,
    pub seq: i64,
    pub sender_handle: String,
    /// Sender-provided timestamp as Unix seconds, matching the client wire
    /// parser and avoiding locale-dependent date formats in the APNs payload.
    pub sent_at: i64,
    /// `true` when the alert body is only a preview (§8.2): the NSE must
    /// refetch the full body before finishing.
    pub truncated: bool,
}

/// Build the §7.5 payload for one delivery of one message.
///
/// * `sender_handle` — the sender's display identity, used for both the
///   alert title and `m.sender_handle`. (The store's `Message` carries only
///   `sender_user_id`; the caller resolves the handle.)
/// * `sound` — the notification sound override; `None` falls back to
///   [`DEFAULT_SOUND`]. Task 15 will pass a per-conversation tone here.
///
/// The returned payload always serializes to at most [`APNS_PAYLOAD_LIMIT`]
/// bytes; see the module docs for the truncation contract.
pub fn build_payload(
    delivery: &Delivery,
    message: &Message,
    sender_handle: &str,
    sound: Option<String>,
) -> PushPayload {
    let mut payload = PushPayload {
        aps: Aps {
            alert: Alert {
                title: sender_handle.to_owned(),
                body: message.body.clone(),
            },
            sound: sound.unwrap_or_else(|| DEFAULT_SOUND.to_owned()),
            mutable_content: 1,
        },
        m: M {
            message_id: message.message_id,
            conversation_id: message.conversation_id,
            seq: delivery.seq,
            sender_handle: sender_handle.to_owned(),
            sent_at: message.sent_at.unix_timestamp(),
            truncated: false,
        },
    };
    truncate_to_fit(&mut payload);
    payload
}

/// Deterministic truncation (§7.5 4 KB budget, §8.2 hook): if the payload
/// is already within the limit it is returned untouched; otherwise
/// `m.truncated` is set and the alert body is shortened to a preview that
/// fits. The preview is ALWAYS strictly shorter than the original body —
/// even when flipping `truncated` (`false`→`true` saves a serialized byte)
/// would alone bring the full body under the limit — so `truncated: true`
/// is a trustworthy signal that the client is missing content and must
/// refetch (§8.2).
///
/// Algorithm: measure the fixed overhead by serializing with an EMPTY alert
/// body (after flipping `truncated`, so its bytes are accounted for), then
/// start from the raw-byte budget and shrink by the overshoot until the
/// serialized form fits. Termination is guaranteed because JSON escaping
/// only ever EXPANDS bytes, so removing `n` raw body bytes always removes
/// at least `n` serialized bytes. The cut is always rounded down to a UTF-8
/// char boundary.
fn truncate_to_fit(payload: &mut PushPayload) {
    if serialized_len(payload) <= APNS_PAYLOAD_LIMIT {
        return;
    }
    payload.m.truncated = true;
    let full_body = std::mem::take(&mut payload.aps.alert.body);
    let overhead = serialized_len(payload);
    let budget = APNS_PAYLOAD_LIMIT.saturating_sub(overhead);
    let mut end = floor_char_boundary(&full_body, budget);
    if end == full_body.len() {
        // The whole body fits once `truncated` flipped — shorten anyway so
        // the preview contract holds (remove at least the last scalar).
        end = floor_char_boundary(&full_body, full_body.len().saturating_sub(1));
    }
    loop {
        payload.aps.alert.body = full_body[..end].to_owned();
        let len = serialized_len(payload);
        if len <= APNS_PAYLOAD_LIMIT || end == 0 {
            // `end == 0` can only happen when the fixed fields alone exceed
            // the budget (a pathologically long handle) — the preview is
            // then empty and there is nothing left to shrink.
            break;
        }
        let overshoot = len - APNS_PAYLOAD_LIMIT;
        end = floor_char_boundary(&full_body, end.saturating_sub(overshoot));
    }
}

/// Serialized byte length of the payload. Serialization cannot fail (every
/// field is a string, number, bool, or UUID).
fn serialized_len(payload: &PushPayload) -> usize {
    serde_json::to_vec(payload)
        .expect("PushPayload always serializes")
        .len()
}

/// The largest index `<= i` that lies on a UTF-8 char boundary of `s`.
fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::OffsetDateTime;

    fn fixtures(body: &str) -> (Delivery, Message) {
        let now = OffsetDateTime::now_utc();
        (
            Delivery {
                message_id: Uuid::new_v4(),
                recipient_device_id: Uuid::new_v4(),
                seq: 7,
                apns_status: None,
                delivered_at: None,
                read_at: None,
            },
            Message {
                message_id: Uuid::new_v4(),
                conversation_id: Uuid::new_v4(),
                sender_user_id: Uuid::new_v4(),
                body: body.to_owned(),
                sent_at: now,
                received_at: now,
            },
        )
    }

    #[test]
    fn short_body_is_not_truncated_and_carries_all_coordinates() {
        let (delivery, message) = fixtures("hello");
        let payload = build_payload(&delivery, &message, "alice", None);
        assert!(!payload.m.truncated);
        assert_eq!(payload.aps.alert.body, "hello");
        assert_eq!(payload.aps.alert.title, "alice");
        assert_eq!(payload.aps.sound, DEFAULT_SOUND);
        assert_eq!(payload.aps.mutable_content, 1);
        assert_eq!(payload.m.message_id, message.message_id);
        assert_eq!(payload.m.conversation_id, message.conversation_id);
        assert_eq!(payload.m.seq, 7);
        assert_eq!(payload.m.sender_handle, "alice");
        assert_eq!(payload.m.sent_at, message.sent_at.unix_timestamp());
        // The sound override is honored (Task 15's hook).
        let payload = build_payload(
            &delivery,
            &message,
            "alice",
            Some("alice_tone.caf".to_owned()),
        );
        assert_eq!(payload.aps.sound, "alice_tone.caf");
    }

    #[test]
    fn truncation_is_deterministic() {
        let (delivery, message) = fixtures(&"x".repeat(10 * 1024));
        let a = build_payload(&delivery, &message, "alice", None);
        let b = build_payload(&delivery, &message, "alice", None);
        assert_eq!(a, b, "same inputs must produce byte-identical payloads");
        assert!(a.m.truncated);
        assert!(serialized_len(&a) <= APNS_PAYLOAD_LIMIT);
        // The preview is a strict prefix of the original body.
        assert!(message.body.starts_with(&a.aps.alert.body));
        assert!(a.aps.alert.body.len() < message.body.len());
    }
}

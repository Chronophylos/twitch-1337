//! EventSub WebSocket message decoding.
//!
//! Decoding never reports notification payload contents: a malformed whisper
//! event becomes [`Event::Malformed`] without the serde error, whose message
//! can quote field values (ADR-0018).

use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use super::InboundWhisper;

/// The only subscription type the client creates today.
pub(super) const WHISPER_SUBSCRIPTION: &str = "user.whisper.message";

/// One decoded text frame.
pub(super) enum Frame {
    Welcome {
        session_id: String,
        keepalive: Option<Duration>,
    },
    Keepalive,
    Notification {
        message_id: String,
        event: Event,
    },
    Reconnect {
        url: String,
    },
    Revocation {
        subscription_type: String,
        status: String,
    },
    Unknown {
        message_type: String,
    },
}

/// The event carried by a notification.
pub(super) enum Event {
    Whisper(InboundWhisper),
    /// A subscription type this client does not handle.
    Unsupported(String),
    /// A whisper notification whose event did not decode.
    Malformed,
}

#[derive(Deserialize)]
struct Envelope {
    metadata: Metadata,
    #[serde(default)]
    payload: Value,
}

#[derive(Deserialize)]
struct Metadata {
    message_id: String,
    message_type: String,
    #[serde(default)]
    subscription_type: Option<String>,
}

#[derive(Deserialize)]
struct SessionPayload {
    session: Session,
}

#[derive(Deserialize)]
struct Session {
    id: String,
    #[serde(default)]
    keepalive_timeout_seconds: Option<u64>,
    #[serde(default)]
    reconnect_url: Option<String>,
}

#[derive(Deserialize)]
struct RevocationPayload {
    subscription: Subscription,
}

#[derive(Deserialize)]
struct Subscription {
    #[serde(rename = "type")]
    kind: String,
    status: String,
}

#[derive(Deserialize)]
struct WhisperPayload {
    event: WhisperEvent,
}

#[derive(Deserialize)]
struct WhisperEvent {
    from_user_id: String,
    from_user_login: String,
    whisper_id: String,
    whisper: WhisperBody,
}

#[derive(Deserialize)]
struct WhisperBody {
    text: String,
}

/// Decode one text frame. Errors only describe the envelope and session
/// payloads, which carry no viewer data.
pub(super) fn parse(text: &str) -> Result<Frame, serde_json::Error> {
    let Envelope { metadata, payload } = serde_json::from_str(text)?;
    let frame = match metadata.message_type.as_str() {
        "session_welcome" => {
            let SessionPayload { session } = serde_json::from_value(payload)?;
            Frame::Welcome {
                session_id: session.id,
                keepalive: session.keepalive_timeout_seconds.map(Duration::from_secs),
            }
        }
        "session_keepalive" => Frame::Keepalive,
        "session_reconnect" => {
            let SessionPayload { session } = serde_json::from_value(payload)?;
            match session.reconnect_url {
                Some(url) => Frame::Reconnect { url },
                None => Frame::Unknown {
                    message_type: metadata.message_type,
                },
            }
        }
        "revocation" => {
            let RevocationPayload { subscription } = serde_json::from_value(payload)?;
            Frame::Revocation {
                subscription_type: subscription.kind,
                status: subscription.status,
            }
        }
        "notification" => Frame::Notification {
            message_id: metadata.message_id,
            event: parse_event(metadata.subscription_type, payload),
        },
        _ => Frame::Unknown {
            message_type: metadata.message_type,
        },
    };
    Ok(frame)
}

fn parse_event(subscription_type: Option<String>, payload: Value) -> Event {
    match subscription_type.as_deref() {
        Some(WHISPER_SUBSCRIPTION) => match serde_json::from_value::<WhisperPayload>(payload) {
            Ok(WhisperPayload { event }) => Event::Whisper(InboundWhisper {
                from_user_id: event.from_user_id,
                from_login: event.from_user_login,
                text: event.whisper.text,
                whisper_id: event.whisper_id,
            }),
            Err(_) => Event::Malformed,
        },
        _ => Event::Unsupported(subscription_type.unwrap_or_default()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn frame(message_type: &str, subscription_type: Option<&str>, payload: Value) -> String {
        json!({
            "metadata": {
                "message_id": "m1",
                "message_type": message_type,
                "message_timestamp": "2026-11-28T12:00:00Z",
                "subscription_type": subscription_type,
            },
            "payload": payload,
        })
        .to_string()
    }

    #[test]
    fn decodes_welcome() {
        let text = frame(
            "session_welcome",
            None,
            json!({"session": {"id": "s1", "status": "connected", "keepalive_timeout_seconds": 10, "reconnect_url": null}}),
        );
        let Ok(Frame::Welcome {
            session_id,
            keepalive,
        }) = parse(&text)
        else {
            panic!("expected welcome");
        };
        assert_eq!(session_id, "s1");
        assert_eq!(keepalive, Some(Duration::from_secs(10)));
    }

    #[test]
    fn decodes_whisper_notification() {
        let text = frame(
            "notification",
            Some(WHISPER_SUBSCRIPTION),
            json!({"subscription": {}, "event": {
                "from_user_id": "7", "from_user_login": "rat", "from_user_name": "Rat",
                "to_user_id": "42", "to_user_login": "bot", "to_user_name": "Bot",
                "whisper_id": "w1", "whisper": {"text": "hi"}
            }}),
        );
        let Ok(Frame::Notification {
            message_id,
            event: Event::Whisper(whisper),
        }) = parse(&text)
        else {
            panic!("expected whisper");
        };
        assert_eq!(message_id, "m1");
        assert_eq!(whisper.from_user_id, "7");
        assert_eq!(whisper.from_login, "rat");
        assert_eq!(whisper.text, "hi");
        assert_eq!(whisper.whisper_id, "w1");
    }

    #[test]
    fn malformed_whisper_is_not_an_error() {
        let text = frame(
            "notification",
            Some(WHISPER_SUBSCRIPTION),
            json!({"event": {"from_user_id": 7}}),
        );
        assert!(matches!(
            parse(&text),
            Ok(Frame::Notification {
                event: Event::Malformed,
                ..
            })
        ));
    }

    #[test]
    fn decodes_reconnect_and_revocation() {
        let reconnect = frame(
            "session_reconnect",
            None,
            json!({"session": {"id": "s1", "keepalive_timeout_seconds": null, "reconnect_url": "wss://x"}}),
        );
        assert!(matches!(parse(&reconnect), Ok(Frame::Reconnect { url }) if url == "wss://x"));
        let revocation = frame(
            "revocation",
            Some(WHISPER_SUBSCRIPTION),
            json!({"subscription": {"type": WHISPER_SUBSCRIPTION, "status": "authorization_revoked"}}),
        );
        assert!(matches!(
            parse(&revocation),
            Ok(Frame::Revocation { status, .. }) if status == "authorization_revoked"
        ));
    }
}

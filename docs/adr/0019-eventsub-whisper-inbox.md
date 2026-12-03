---
status: accepted
date: 2026-11-28
summary: Whispers arrive over an EventSub WebSocket client, with no IRC fallback
relates: [ADR-0015, ADR-0018]
---

# ADR-0019: Whispers are received through EventSub WebSocket

## Context

The Rat needs to receive whispers to the bot. The bot is IRC-only today;
`router.rs` routes `ServerMessage::Whisper`, but no handler reads it.
Twitch's whisper documentation names exactly one receive path, the EventSub
subscription `user.whisper.message` (scope `user:read:whispers` or
`user:manage:whispers`), and does not mention IRC. Whether IRC still delivers
whispers is undocumented and unverified.

## Decision

Receive whispers through an EventSub WebSocket client in
`crates/core/src/twitch/eventsub/`:

- Connect to `wss://eventsub.wss.twitch.tv/ws` with the existing
  `tokio-tungstenite` dependency (rustls, ring per ADR-0007).
- After the welcome message, create the subscriptions through Helix
  `POST /eventsub/subscriptions` with the bot user token. The bot token
  already carries `user:manage:whispers` for sending.
- Reconnect on a missed keepalive (`keepalive_timeout_seconds + 5 s`), follow
  `session_reconnect` to the new URL, back off on failures.
- The client is a task under `TaskSupervisor` and races
  `wait_for_cancellation` on every await. Events go to consumers over an
  `mpsc`, not the IRC broadcast channel.
- A refused subscription or a lost connection is an operational failure:
  `warn`, retry, `eventsub.connected` gauge 0. It never aborts startup or
  becomes a Fault.

The client is general (a list of subscriptions); `user.whisper.message` is
its only subscription for now. The `ServerMessage::Whisper` router arm is
removed. No IRC fallback: deduplicating two sources for an undocumented path
is not worth it.

## Consequences

- A second long-lived connection to Twitch with its own reconnect state
  machine, tested against a fake WebSocket server.
- Later Council features (polls, channel point redemptions) can add EventSub
  subscriptions without new transport code.
- If the EventSub connection is down, whispers sent meanwhile are lost;
  EventSub does not replay them.

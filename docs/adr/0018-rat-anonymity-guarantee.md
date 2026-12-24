---
status: accepted
date: 2026-11-28
summary: No record, log or export ties a Rat Message's sender to its content
relates: [ADR-0013, ADR-0019]
---

# ADR-0018: Rat messages are fully anonymous

## Context

The Rat (first Council feature) delivers a viewer's whispered message to a
recipient by whisper or in chat without naming the sender. Anonymity can mean
different things: hidden from the recipient and chat but recorded for Mods,
hidden from everyone but the Owner, or not recorded at all.

A recorded link would allow unmasking abusers and banning them from the Rat.
It would also make every viewer trust that Mods unmask only for abuse, and it
turns the bot into a store of who said what anonymously.

See also: the spec `2026-11-28-council-rat-design.md`.

## Decision

No persistent record, export or log line at any level holds the sender
together with the content of a Rat Message. Concretely:

- The bot keeps no message → sender mapping, not even in memory with a TTL.
  Recipients cannot reply.
- Per-sender rate-limit counters (user id → timestamps) live in memory only,
  hold no content, and reset on restart.
- No span, log or metric of the Rat carries the sender's or recipient's id or
  login. The router no longer tags or dumps inbound whispers; EventSub whisper
  events are never logged with `?event`.
- The guard model sees only the text. Its call runs outside a Turn, so
  Langfuse gets no user id. The text is exported with the guard span.
- There is no per-sender ban and no unmasking, for anyone. Abuse control is
  the guard model for chat delivery, rate limits, and the Owner's off switch.

Out of scope: an operator running the process with `RUST_LOG=trace`, where
dependencies may print raw protocol frames. The process must see the sender
to rate-limit them; the guarantee covers what the bot records and exports.

`whisper_recipients.ron` (existing, used for Twitch's first-whisper length
limit) keeps listing user ids the bot has ever whispered, which now includes
Rat senders (confirmations) and recipients. It holds no content, no time and
no direction, so it does not link a sender to a message.

## Consequences

- Abuse cannot be traced to an account. Alts are cheap, so limits and the
  guard are the only brakes, and the Owner is the only one who can stop the
  Rat.
- Debugging a single delivery relies on `rat.outcome` and timing, never on
  who was involved.
- Any later Council feature that wants a reply channel or moderation by
  sender needs a new decision that supersedes this one.
- A test asserts that a full Rat run emits no sender or recipient identity
  and no text outside the guard span.

## Amendments

- 2026-12-23 (#1040): the text of a Chat Delivery, already public in chat, also enters the in-memory Chat History as a Utility line with no sender. Aurora and Grok may read it, and a Recap Note may paraphrase it. The prompts that contain it are exported with their `chat` spans; no span says who sent it. The decision is unchanged: no record joins a sender to a message. Their prompt says that nobody knows the sender and that they must not guess.

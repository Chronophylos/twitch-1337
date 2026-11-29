# The Council: Rat (anonymous messages) — Design

**Date:** 2026-11-28
**Status:** Approved (design grilling)
**Related:** ADR-0018 (Rat anonymity guarantee), ADR-0019 (EventSub whisper
inbox), ADR-0012 (errors), ADR-0013 (observability), ADR-0015 (lifecycle)

## Problem

Viewers want to tell someone something without saying who they are. The
**Council** is the umbrella for chat-democracy features; voting comes later.
Its first feature is the **Rat**: a viewer whispers the bot, and the bot
delivers the message to a recipient, either by whisper or in chat, without
revealing the sender. In channel lore, the messages are carried by a swarm of
rats.

## Shape

```mermaid
flowchart LR
  W["Viewer whispers bot<br/>!rat [chat] @x text"] --> E[EventSub user.whisper.message]
  E --> R[Rat handler]
  R --> G{checks}
  G -->|whisper| H[Helix Send Whisper → x]
  G -->|chat| M[guard model] --> S[say in channel]
  R --> C[confirmation whisper → sender]
```

## Decisions from grilling

| # | Area | Decision |
|---|---|---|
| 1 | Anonymity | Fully anonymous. Nothing persists, logs or exports the sender together with the content. No unmasking, no per-sender ban (ADR-0018) |
| 2 | Rate state | Per-sender counters in memory only, never linked to content; reset on restart |
| 3 | Senders | Anyone who can whisper the bot. No activity or account-age gate |
| 4 | Delivery | Sender chooses whisper or chat per message. No recipient opt-out. A failed whisper never falls back to chat |
| 5 | Screening | Chat delivery passes a guard model (gpt-oss-safeguard) first. Whisper delivery is not screened. Kill switch `council.rat.enabled` |
| 6 | Feedback | Every outcome is confirmed to the sender by whisper. Shared daily whisper budget plus a Rat cap |
| 7 | Recipients | Any existing Twitch login except the bot, both Mouths, and the sender |
| 8 | Syntax | `!rat @x text`, `!rat chat @x text`, `!rat hilfe`. Over-long text is rejected, never truncated |
| 9 | Public chat | `!rat` typed in chat is ignored. No alias. Not a chat `Command` |
| 10 | Discovery | HTML-only section on `/commands`. Not in `/commands.json`, autocomplete or `!help` |
| 11 | Limits | See § Limits |
| 12 | Inbox | EventSub WebSocket `user.whisper.message` (ADR-0019). IRC whisper routing removed |
| 13 | Dashboard | Settings group **The Council → Rat**. No status page; observability via signals |
| 14 | Off switch | Owner only, through `/settings` |
| 15 | Replies | None. A delivered message cannot be answered |

## Syntax

The whisper text is trimmed. The first token must be `!rat` (case
insensitive); anything else, and any `!rat` that does not parse, gets H.

| Whisper | Meaning |
|---|---|
| `!rat @x text` | deliver `text` to `x` by whisper |
| `!rat chat @x text` | deliver `text` to `x` in chat |
| `!rat hilfe` | H |

The recipient token is a Twitch login with or without `@`
(`[A-Za-z0-9_]{1,25}`, compared lowercased). `text` is everything after it,
trimmed. `council/mod.rs` dispatches verbs so voting can add `!rat vote …`
later without breaking the syntax.

## Pipeline

One handler task processes whispers one at a time. Volume is tiny, and
serial processing keeps counter checks and budget reservations free of
races. The guard call is bounded by its profile timeout.

1. `enabled` off → R1.
2. Parse → H, R2 (empty text).
3. Text checks: control characters or line breaks → R4.
4. Recipient checks: self → R11a; bot or a Mouth login → R11b.
5. Resolve the login to a user id via Helix `GET /users?login=` (cached 1 h).
   Unknown → R10.
6. Length check against the final delivery line (§ Lengths) → R3.
7. Rate limits: sender interval → R5, sender daily → R6, recipient hourly →
   R7, chat global hourly → R8.
8. Whisper budget: reserve the recipient slot (whisper delivery) and the
   sender slot (confirmation) → R9 if the Rat cap or the global 40 would be
   exceeded. If not even the sender slot is free, drop silently (`debug`, no
   ids).
9. Chat only: guard. No profile configured, timeout, provider error or
   unparsable answer → R13 (fail closed). Violation → R12.
10. Deliver: whisper → D2; chat → D1 through the normal outbound path.
    Whisper `400` (recipient blocks strangers) → R14; any other Twitch error
    or `429` → R15.
11. Confirm: C1 (whisper handed over) or C2 (posted in chat). Counters are
    charged only for a message that was delivered.

Twitch returns `204` even when it silently drops a whisper it suspects of a
policy violation, so C1 says "on the way", never "delivered".

## Lengths

- Chat: the whole D1 line must pass `chat_sender::fits_outbound`
  (480 bytes). R3 reports the remaining room for `text`.
- Whisper: D2 must fit 500 characters when the bot has never whispered the
  recipient (`whisper_recipients.ron`), 10 000 otherwise.
- Confirmations and rejections are short and always fit the first-whisper
  limit.

Never truncate: shortening an anonymous message changes what someone said,
and the sender could not see or fix it.

## Limits

All live knobs on `/settings → The Council → Rat`; `0` disables a limit.
Counters live in memory; days are Berlin days.

| Knob | Default | Range |
|---|---|---|
| `council.rat.whisper.sender_interval_secs` | 120 | 0–86 400 |
| `council.rat.whisper.sender_daily` | 10 | 0–100 |
| `council.rat.whisper.recipient_hourly` | 5 | 0–100 |
| `council.rat.chat.sender_interval_secs` | 600 | 0–86 400 |
| `council.rat.chat.sender_daily` | 3 | 0–100 |
| `council.rat.chat.recipient_hourly` | 2 | 0–100 |
| `council.rat.chat.global_hourly` | 6 | 0–100 |
| `council.rat.whisper_daily_cap` | 20 | 0–40 |

Chat is stricter on purpose: it is public, costs a guard call, and is the
path that can get the bot account actioned.

## Whisper budget

Twitch allows 40 unique whisper recipients per day per sending account, and
no higher limit exists. `HelixWhisperSender` gains a `WhisperBudget` that
counts unique recipients per Berlin day for every caller (`!news`, Rat). A
caller tags its sends (`rat`, `news`); the Rat additionally checks its own
share against `whisper_daily_cap`. Whispering a user already counted today is
free. The budget lives in memory; after a restart Twitch's `429` is the
backstop and maps to R15.

## Guard

- Knob `council.rat.guard_profile`: dropdown of **Chat** profiles, resolved
  per call through `LlmRegistry`. Empty means chat delivery is off (R13),
  whisper delivery still works.
- Intended model: `openai/gpt-oss-safeguard-20b` (OpenRouter) or
  `gpt-oss-safeguard:20b` (Ollama on the homelab). Not a Decision profile:
  safeguard expects the policy as the system message, which the Decisions
  API does not expose.
- Policy baked in `crates/data/assets/prompts/council/guard.md`: slurs,
  threats, sexual content, doxxing, targeted harassment, and other content
  that would breach Twitch's terms if posted by the bot. It requires the
  answer `{"violation": 0|1, "category": "<slug>"}` with a fixed category set
  (`slur`, `threat`, `sexual`, `doxxing`, `harassment`, `other`, `none`).
- Reasoning effort `low`.
- Input is the message text only. The call runs inside
  `metrics::with_llm_scope` (`ai.agent = rat_guard`) and outside
  `observability::with_turn`, so Langfuse never gets a `langfuse.user.id`.
- The category never reaches the sender (R12 is generic), so the policy
  cannot be probed word by word.

## Recipients

Any existing Twitch login, resolved through Helix and cached in memory
(login → id, 1 h; unknown logins cached 5 min). Excluded: the bot's own
login, the configured Aurora and Grok Mouth logins, and the sender.

## Messages

German, swarm voice. Emotes are separate words so 7TV recognizes them; they
do not render in whispers, which is accepted. Rat rejections do **not** use
the `reply_emotes` pools. The four emotes are knobs under
`council.rat.emotes` (single tokens, ≤ 25 characters, like `reply_emotes`):

| Role | Default | Used in |
|---|---|---|
| `working` | `Ratting` | D1, D2, C1, C2 |
| `sleeping` | `ratBedge` | R1, R5, R6 |
| `stern` | `Ratgebod` | all other rejections |
| `shake` | `RatShake` | H |

| ID | Surface | Text |
|---|---|---|
| D1 | Chat | `Ratting @x, <rat> bringt dir was aus Ratannia: <text>` |
| D2 | Whisper → recipient | `Ratting <rat> bringt dir was aus Ratannia: <text>` |
| C1 | Whisper → sender | `Ratting Unterwegs, wir quetschen uns durch den Gully…` |
| C2 | Whisper → sender | `Ratting Zugestellt. Lang lebe Ratannia.` |
| H | Whisper → sender | `Hof von Ratannia. Der Plan: 1. Long Island nehmen. 2. Ratannia ausrufen. 3. Post zustellen: !rat @wer text (Flüstern) oder !rat chat @wer text (Chat). RatShake` |
| R1 | disabled | `Der Rattenkönig schläft. ratBedge` |
| R2 | empty text | `Und was sollen wir tragen? Ratgebod` |
| R3 | too long | `Zu schwer. Mehr als N Zeichen schleppen wir nicht. Ratgebod` |
| R4 | line break / control char | `Eine Zeile reicht. Ratgebod` |
| R5 | sender interval | `Wir sind noch aus der Puste. ratBedge` |
| R6 | sender daily | `Für heute reicht's. ratBedge` |
| R7 | recipient hourly | `@x hat erstmal genug Ratten. Ratgebod` |
| R8 | chat global hourly | `Der Chat hat erstmal genug von uns. Ratgebod` |
| R9 | whisper budget | `Alle drei Millionen sind unterwegs. Ratgebod` |
| R10 | unknown recipient | `Wer soll @x sein? Ratgebod` |
| R11a | recipient is sender | `An dich selbst? Ratgebod` |
| R11b | recipient is bot / Mouth | `Nö, Topsider. Ratgebod` |
| R12 | guard violation | `Königliches Dekret: nein, Crumbum. Ratgebod` |
| R13 | guard unavailable | `Im Chat streiken wir gerade. Ratgebod` |
| R14 | recipient blocks strangers | `@x macht nicht auf. Ratgebod` |
| R15 | Twitch error | `Fairfax hat eine Ratte erwischt. Vermizid. Ratgebod` |

The voice is Deadlock's Rat King. `<rat>` is a courier drawn at random per
delivery from his Rat Swarm roster (`messages::ROSTER`), never derived from
the sender. One delivery in 50 is Rabies Ronnie's instead: `Rabies Ronnie hat
ein Geschenk für dich. Überraschung, es ist Tollwut! Und: <text>`. Of the
rest, one in 10 goes to a gang or pack (`messages::CREWS`): `Ich hab 'ne
ganze Menge Ratten, Baby! <crew> dir: <text>`, e.g. `Die Pantegana Boys
bringen dir: …`. The length check (§ Lengths) measures against the widest
courier frame, so whether a text fits never depends on the draw.

D1 always starts with the `working` emote, so the posted line can never
begin with `!` or `/` and trigger another bot. R14 deliberately does not
suggest chat delivery: the recipient opted out of strangers' whispers.

## Settings

New settings nav group **The Council** with the card **Rat**
(`settings/council.rs`, `#[derive(Knobs)]`): `enabled` (default `false`),
`guard_profile`, `whisper_daily_cap`, the limits above, and `emotes.*`. All
live. `/settings` is owner-only, so only the Owner can switch the Rat off.
Validation: `guard_profile` must name a Chat profile or be empty; emote
tokens follow the `reply_emotes` rules.

## Discovery

`/commands` gets an HTML-only section "Der Rat (nur per Flüstern)", rendered
only while `council.rat.enabled` is on: syntax, that senders are anonymous,
that chat delivery is screened by a model, that recipients cannot opt out
and cannot reply. `/commands.json`, `!help` and the catalog are unchanged.

## EventSub inbox

See ADR-0019. `crates/core/src/twitch/eventsub/` is a general client:
connects to `wss://eventsub.wss.twitch.tv/ws` with `tokio-tungstenite`,
creates subscriptions through Helix `POST /eventsub/subscriptions` with the
bot user token once the welcome message delivers a session id, watches
`keepalive_timeout_seconds + 5 s`, follows `session_reconnect`, reconnects
with backoff, and races `wait_for_cancellation` on every await (ADR-0015). It
hands events to consumers over an `mpsc`; today the only subscription is
`user.whisper.message`, delivered as
`EventSubEvent::Whisper { from_id, from_login, text, whisper_id }`. A refused
subscription logs a `warn` and leaves the Rat deaf; startup never aborts.
The `ServerMessage::Whisper` arm in `router.rs` is removed.

## Observability

Follows `docs/observability.md`; the doc's name table gains every new
attribute in the same change.

| Signal | Kind | Attributes / labels |
|---|---|---|
| `rat.message` | span (RED by collector) | `rat.delivery` = `whisper`/`chat`/`none`; `rat.outcome` = `handed_over`, `disabled`, `invalid`, `rate_limited`, `budget`, `unknown_recipient`, `excluded_recipient`, `guard_blocked`, `guard_error`, `recipient_blocks_whispers`, `twitch_error` |
| `rat.guard` | child span of `rat.message`, parent of the `llm` crate's `chat` span | `ai.agent = rat_guard`, `rat.guard.category` |
| `llm.tokens` / `llm.cost` | existing counters | `ai.agent = rat_guard`, `ai.profile` |
| `whisper.budget.used` | gauge | `whisper.caller` = `rat`/`news` |
| `eventsub.connected` | gauge 0/1 | — |

Never on any Rat span, log or metric: sender id or login, recipient id or
login, message text. The guard span's `gen_ai.prompt` carries the text and is
exported (OTel/Langfuse) without any user. `info` only for state changes
(EventSub connected/lost, subscription refused). See ADR-0018.

## Out of scope

- Replies to anonymous messages.
- Recipient opt-out.
- A mod-reachable off switch, a status page, a log of blocked messages.
- Voting (later Council feature under `council/vote/`, `!rat vote …`).

## Accepted risks

- Any account, including fresh alts, can post anonymous text in chat; between
  the guard and the owner-only off switch, only the limits slow an abuse wave.
- A restart resets counters and the whisper budget; Twitch's `429` is then
  the only budget limit.
- Text that passes through the guard is exported with the guard span,
  without a sender.

## Tests

- Unit: parser (verbs, logins, `@`, whitespace), length math per delivery,
  each limit window, budget reservation (free re-whisper, Rat cap vs global
  40, sender-slot drop), guard answer parsing (fail closed).
- Integration (`TestBotBuilder`, fake EventSub source, `FakeWhisperSender`,
  wiremock for Helix users and the guard): one test per outcome asserting the
  confirmation text and that nothing reaches chat on rejection; D1 shape;
  disabled Rat; R14 on whisper `400`.
- EventSub client: fake WebSocket server for welcome → subscribe → notification,
  keepalive timeout reconnect, `session_reconnect` handover, cancellation.
- Anonymity: a capture layer over `tracing` asserts that a full Rat run emits
  no field containing the sender id, sender login or message text outside the
  guard `chat` span.

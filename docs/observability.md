# Observability

How to log, where to put spans, and what to measure. The pipeline shape and
why it is shaped this way: [ADR-0013](adr/0013-observability-pipeline.md).
Errors: [ADR-0012](adr/0012-error-design.md) — this doc extends, never
overrides, its logging rules.

**Signals** are logs, traces, and metrics. Not "telemetry": that word is
aircraft state (`CONTEXT.md`).

## Deployment checks

Move IRC monitors from `/healthz` to `/readyz`. Both endpoints return public,
uncached JSON. `/readyz` returns 200 while IRC is connected and 503 otherwise.
`/healthz` returns 200 even during an IRC outage. Check its `build` and
`revision` against the expected build number and full commit SHA before
confirming a rollout: the previous process can still answer during a restart.

Managed deployments require the dashboard. For a standalone bot with the
dashboard disabled, `--healthcheck` only checks that configuration loads.
Run `--self-check` offline to check configuration, CA certificates and atomic
writes in `DATA_DIR` without starting the bot or contacting Twitch.

## Records vs signals

A file under `$DATA_DIR` read by the product (dreamer, dashboard, chat) is a
**record** and stays a file: transcripts, the memory-edit audit log,
`schedule_runtime.ron`. Anything only an operator reads to diagnose is a
**signal** and goes through `tracing` — no bespoke journal files.

## Spans

A trace is one unit of work started by one stimulus.

|Stimulus|Root span|
|---|---|
|Inbound IRC message|`irc.message` (router, carried on the `Inbound` envelope)|
|Schedule due|`schedule.fire`|
|Flight tracker tick|`tracker.poll_cycle`|
|Flight tracker command outside a poll|`tracker.command`|
|Alert feed tick|`alerts.poll`, one per feed polled|
|Dreamer run|`dreamer.ritual`|
|Observed chat judged by the Decision model|`aurora.evaluation`, one per request and open until its Proactive Turn and message are over, with `ai.profile`, `aurora.candidates` and `aurora.outcome`|
|Daily 13:37 window|`tracker_1337.window`, from the 13:36 wake through the stats post|
|Dashboard request|`TraceLayer` request span|
|Whisper to the bot (EventSub)|`rat.message`, one per whisper the Rat handles, with `rat.delivery` and `rat.outcome`|
|Startup|`startup`, closed once the bot runs|

Child spans: `handler` (a broadcast consumer acting on an `irc.message`,
`bot.handler`), `command` (one command run under the `commands` handler,
`bot.command.name`; a background command keeps it after the handoff),
`turn` (one Turn: an agent's LLM work for one request, opened by
`observability::with_turn` with `ai.agent`, `ai.profile`,
`ai.turn.session_id` and the speaker's `twitch.user.login`),
`http.client` (outbound HTTP, `otel.kind = client`), `persist.write` (file
persistence), `chat` (LLM call), `execute_tool` (tool execution),
`rat.guard` (the Rat's guard call around its `chat`, `ai.agent = rat_guard`,
`rat.guard.category`).

A Rat message is one tree: `rat.message` → `rat.guard` → `chat` for chat
delivery, plus `http.client` for the Helix lookup and whispers. No Rat span,
log or metric carries a sender or recipient id/login or the message text
(ADR-0018). The text reaches the guard `chat` span's `gen_ai.prompt`, which
runs outside a Turn and so carries no `langfuse.user.id`. The public line of a
chat delivery is ordinary Chat History, so later prompts can contain it too,
never with its sender.

An `!ai` message is one tree: `irc.message` → `handler` → `command` → `turn`
→ `chat` / `execute_tool` → `http.client`. The root ends when the last
handler and command holding it finish, so anything that outlives one handler
run keeps `Inbound::msg`, never the `Inbound`. The dreamer and recap LLM
runs are Turns too, without a speaker.

Outbound HTTP goes through `twitch_1337_outbound::SendTraced` (`send_traced`,
or `send_traced_dynamic` for a URL a viewer or the model supplied), never
`RequestBuilder::send`. The `http.client` span stays open until the body is
read (`TracedResponse::json`/`text`/`bytes`, `read_capped`) or the response is
dropped, so a failed body read lands on it. An HTTP client span is failed on
a transport error, a 5xx, a failed body read, or a status the caller rejects
through `error_for_status`. A 4xx alone is not a failure: several upstreams
answer 404 for "no such thing". (OTel semconv says client 4xx SHOULD be
Error; we deviate on purpose.) A retried lookup (`retry_reads`) is still one
span, with the outcome of the last attempt.

A failed child span carries `error.type` and span status Error
(`otel.status_code = "ERROR"`); `error.type` is never set without it.

Rules:

1. **No span on a loop that outlives one unit of work.** Run-forever tasks
   get none; their per-iteration body gets one.
2. **Handlers open their child span after their filter matches.** A message a
   handler ignores leaves no span.
3. **Children only around I/O or work worth timing:** outbound HTTP, LLM
   call, tool execution, persistence. Pure functions get none.
4. **Every span is `info` level.** No `debug_span!`; the Tempo filter must not
   cut a tree in half.
5. **`#[instrument(skip_all, fields(...))]` only.** Fields are opted in, never
   opted out; a bare `#[instrument]` `Debug`-dumps every argument (payloads,
   secrets). CI greps for `#[instrument` without `skip_all`.
6. **A handled error marks the span.** Where ADR-0012 rule 5 logs, the same
   helper sets the span status to `Error`: `log_handled!(warn, e, "…")` /
   `log_handled!(error, e, field = %x, "…")` logs `error = ?e` once and marks
   the current span with the redacted `{e:#}` chain
   (`util::observability::mark_span_error` where the line is logged
   elsewhere).

## Provider errors

An LLM provider can quote the chat it was sent, so its answer is never logged.
`LlmError::Provider` writes the status and an allowlist of `name=value` pairs
(`llm::ProviderReason`), so `?error` and `%reason` are safe everywhere:

|Name|Meaning|
|---|---|
|`error_code`|the provider's own code, on OpenRouter an HTTP status|
|`param`|the request parameter the provider did not accept, e.g. `tools[3].function.parameters`|
|`limit_source`|the limit that was hit, e.g. `openrouter_new_account`, `openrouter_guardrail_rate_limit`, `openrouter_credits`|
|`error_type`|OpenRouter's typed code, e.g. `rate_limit_exceeded`; the `type` of OpenAI and its clones|
|`blocked_by`|`moderation` or `guardrail`|
|`provider_name`|the upstream behind OpenRouter that refused|
|`provider_code`|that upstream's own code|
|`retry_after_secs`|how long to wait|
|`should_retry`|`false`: the same request will never pass|
|`message`|the provider's words, only for 401, 402, 404 and 429, which are about the account, a limit or the model|

A 429 with `provider_name` or `provider_code` comes from the upstream; one
with `limit_source` comes from OpenRouter. A 400 or a 403 often says more in its
message, which is not logged: the profile test on `/ai-profiles` sends no chat and
shows its owner the whole answer.

The decision requests of proactive Aurora log each reason once per outage, at
most 8 of them, and one line when a request works again. Another profile, a
suspension or switching it off ends the outage without a line.

After a 429 they pause for `retry_after_secs`, at most an hour, or for 60 seconds
if the provider names no time. The line has the length as `pause_secs`. What
ends the outage also ends the pause, and so does a restart. A repeated 429 pauses
again without a line.

## Levels

ADR-0012 fixes `error` / `warn` for failures and `debug`-or-nothing for
Rejections. For everything else, level is set by **rate and audience**:

|Level|Meaning|Rate bound|
|---|---|---|
|`error`|unexpected operational failure, worth acting on|rare|
|`warn`|expected flake, degraded mode, ignored config|rare|
|`info`|process or domain state changed: startup/shutdown, IRC (re)connect, settings saved, flight tracked/landed/lost, schedule fired, Turn completed, alert announced|scales with user actions or domain events, **never with chat volume**|
|`debug`|decisions inside one unit of work: filter outcomes, cooldown hit, poll interval chosen, tool args|per message is fine|
|`trace`|raw payloads|unbounded|

Nothing on the per-message path logs at `info`.

## Sinks and filters

|Sink|Filter|
|---|---|
|stdout|`RUST_LOG`, default `info`|
|`/logs` ring|`info`, fixed|
|OTel logs → Loki|`observability.otel.logs_filter` (settings, live); default `debug` for our crates, `warn` for dependencies|
|OTel traces → Tempo|`observability.otel.traces_filter` (settings, live); default `info` for our crates|
|Langfuse|Turn trees: the `turn` span and every span inside it, whatever `traces_filter` says|

The OTel sinks exist only with `[otel]` in config.toml (endpoint, optional
`auth_header`; restart to add or remove). Until then, and without it, their
filters are `off` and the layers do no export work. Both OTel filters always end
with `hyper=off,reqwest=off,h2=off,opentelemetry=off`: those targets sit on
the export path, and exporting their events would feed back into itself.
Resource attributes on every signal: `service.name = twitch-1337`,
`service.version` = BUILD_NUM, `vcs.ref.head.revision` = GIT_SHA.

Langfuse is a second span sink on the same tracer provider, on with
`[langfuse]` and independent of `[otel]` (ADR-0013 decision 5). The traces
layer runs behind `traces_filter` *or* `[turn]=info` (spans only), so Turn
trees are traced even when `traces_filter` is narrowed or `[otel]` is absent.
Langfuse gets only the Turn's spans, never its ancestors: its copy of the
`turn` span has no parent, so Langfuse shows the Turn as the trace root (same
trace id as in Tempo), and every copy carries `langfuse.user.id` (the
speaker's login, `<agent>` without one) and `langfuse.session.id`
(`ai.turn.session_id`); the `turn` copy adds `langfuse.trace.name` and
`langfuse.trace.tags`. The collector still gets the Turn inside its
`irc.message` trace. A span only the `[turn]` arm let through skips the
collector, and its collector children hang under its nearest ancestor the
collector gets, so `traces_filter` keeps meaning what it says. Export failure
handling matches the collector's.

Every sink redacts: stdout and the `/logs` ring pass every line, and the OTel
processors every log body, string attribute, span attribute, span event and
span status, through
`util::redact::redact_secrets`, which blanks the value of credential-named
`key=value` pairs (`access_key`, `client_secret`, `refresh_token`, `code`, …)
so a URL in an error never leaks its query secrets. It is a backstop, not a
licence: secrets still stay in `SecretString` and out of log fields.

## Metrics

- **RED comes from spans.** Rate, errors, and duration per span name are
  derived by the collector. Never hand-write a counter or histogram for
  something a span already measures; add a bounded attribute to the span
  instead.
- **Instruments only for state** spans cannot express. All are built in
  `util::observability::metrics` once `enable_otel` has set the meter
  provider; without `[otel]` every recording call returns at once.

  |Instrument|Kind|Labels|Recorded|
  |---|---|---|---|
  |`irc.latency` (ms)|gauge|—|latency EMA, read at each export|
  |`eventsub.connected`|gauge|—|1 while the EventSub session is up with the whisper subscription active, 0 otherwise; read at each export|
  |`whisper.budget.used`|gauge|—|unique whisper recipients counted today (Berlin day; Twitch allows 40), read at each export|
  |`tracker.flights.tracked`|gauge|`aviation.flight.phase`|every phase (zeros included) after each tracker command and poll cycle|
  |`broadcast.lagged`|counter|`bot.handler`|messages skipped on `RecvError::Lagged`|
  |`llm.tokens`|counter|`ai.agent`, `ai.profile`, `gen_ai.token.type`|every completion that reports usage|
  |`llm.cost` (USD)|counter|`ai.agent`, `ai.profile`|every completion that reports a cost (OpenRouter)|
  |`memory.bytes`|gauge|`memory.kind`|`*.md` bytes on disk, sampled every 60 s on a blocking thread; the export reads the cached sizes|
  |`otel.sdk.exporter.span.exported` / `otel.sdk.exporter.log.exported`|counter|`error.type` on failures|items per finished export; a failed export is a dropped batch|

  `llm` hands usage to a hook (`llm::set_usage_hook`); the counters take
  `ai.agent` / `ai.profile` from the enclosing `metrics::with_llm_scope`, or
  `unknown` outside one. Wrap every new LLM call site in a scope.
- **Labels are bounded sets.** Never a user id, login, message text, callsign,
  or other open-ended value as a metric label — those belong on spans and logs.

## Attribute names

OTel semantic conventions first, project namespace for the rest. Domain names
use `CONTEXT.md` terms. One concept has one name across span attributes, log
fields, and metric labels. Semconv constants come from
`opentelemetry-semantic-conventions`; project names are constants in
`observability::attr` (used for metric labels and exporter mapping — `tracing`
field syntax needs literals, so spans and logs rely on this table).

|Name|Meaning|Metric label|
|---|---|---|
|`gen_ai.provider.name`|AI provider; values are `AiProvider` names (`open_router`, `open_ai`, `open_ai_compatible`)|yes|
|`gen_ai.request.model`|upstream model id|yes|
|`gen_ai.operation.name`|`chat`, `execute_tool`, …|yes|
|`gen_ai.tool.name`|tool called by the model; `unknown` when it names a tool the request did not offer|yes|
|`gen_ai.usage.input_tokens` / `output_tokens`|token counts|no (value)|
|`gen_ai.usage.cost`|billed USD of a `chat` call when the provider reports it (OpenRouter); OTel attribute only|no (value)|
|`gen_ai.prompt` / `gen_ai.completion`|`chat` input messages (JSON `[{role, content}]`) and output (text, or JSON `[{name, arguments}]` of the tool calls); OTel attributes only, never on stdout or the ring, set only when the span is exported|**no**|
|`gen_ai.tool.call.arguments` / `gen_ai.tool.call.result`|`execute_tool` input (the call's JSON arguments) and output (the result text; never an image the tool showed to the model), set by `llm::execute_tool`; OTel attributes only, set only when the span is exported|**no**|
|`gen_ai.token.type`|token direction of an `llm.tokens` count: `input`, `output`|yes|
|`http.request.method`, `http.response.status_code`, `http.route`|HTTP, client and server|yes (`url.full` no)|
|`server.address`|upstream host; `dynamic` for a URL a viewer or the model supplied (`read_url`, link resolution)|yes|
|`error.type`|error variant name; `cancelled` for a `chat` call its caller dropped (a timeout); for HTTP the status code (`503`) or the failure class (`timeout`, `connect`, `decode`, `body`, `TooLarge`, …)|yes|
|`twitch.channel`|channel login|yes|
|`twitch.user.id` / `twitch.user.login`|chatter|**no**|
|`twitch.message.id`|IRC message id|**no**|
|`bot.handler`|broadcast consumer: `commands`, `emote_usage`, `latency`, `mydealz`, `proactive` (lag only), `tracker_1337`, `transcript`|yes|
|`bot.command.name`|canonical command ID (`ai`, `leaderboard`, `ping_trigger`), the same for every alias and ping|yes|
|`bot.schedule.name`|schedule|yes|
|`ping.name`|Ping|yes|
|`emote.id`|stable 7TV emote id for one Emote Meaning generation|**no**|
|`ai.agent`|agent, or the feature calling the LLM outside one: `aurora`, `aurora_decision`, `grok`, `dreamer`, `emotes`, `recap`, `spoiler`, `feedback`, `rat_guard`, `profile_test`; `unknown` for a call outside `with_llm_scope`|yes|
|`ai.profile`|profile name; `unknown` for a call outside `with_llm_scope`|yes|
|`aurora.candidates`|messages judged by one Decision request|no (value)|
|`aurora.outcome`|what became of an evaluation: `Silent`, `Failed`, `Unusable`, `WouldSpeak`, `Suppressed(<reason>)`; in Active also `TurnSilent`, `TurnFailed`, `Command`, `CountNotSaved`, `Sent`, `Unconfirmed`, `Refused`|yes|
|`memory.kind`|Memory / Scratch file kind: `soul`, `lore`, `character_sheet`, `scratch`|yes|
|`ai.turn.session_id`|Turn session nonce (Langfuse session)|**no**|
|`ai.turn.outcome`|how a Turn ended: `reply`, `notice`, `silent`, `failed`|yes|
|`langfuse.user.id` / `langfuse.session.id`|on every span sent to Langfuse: the Turn's speaker login (`<agent>` without one) and `ai.turn.session_id`; never on the collector's copy|**no**|
|`langfuse.trace.name` / `langfuse.trace.tags`|on Langfuse's copy of the `turn` span: `ai.agent`, and `[ai.agent, ai.profile]`|**no**|
|`aviation.flight.callsign`|Tracked Flight callsign|**no**|
|`aviation.flight.phase`|Flight Phase: `unknown`, `ground`, `takeoff`, `climb`, `cruise`, `descent`, `approach`, `landing`|yes|
|`aviation.provider`|ADS-B / Aviationstack source|yes|
|`aviation.tracker.flights`|Tracked Flights at the start of a poll cycle|no (value)|
|`aviation.tracker.command`|flight tracker command kind (`track`, `untrack`, `status`, `info`, `snapshot`, `delete_from_web`, `set_arrival_ping`)|yes|
|`aviation.flight.identifier`|identifier a Tracked Flight was requested by (callsign or hex)|**no**|
|`aviation.flight.hex`|Tracked Flight ICAO 24-bit hex|**no**|
|`aviation.flight.target_confirmation`|Target Confirmation of a Tracked Flight|yes|
|`aviation.tracker.decision`|flight tracker decision kind (`adsb_poll_result`, `phase_transition`, `diversion_decision`, `tracking_removal`, `flight_route_lookup`, `aviationstack_metadata`, `track_started`)|yes|
|`aviation.tracker.detail`|JSON payload of a flight tracker decision, secrets stripped|**no**|
|`bot.persist.file`|file written by `util::persist`: RON file name (`pings.ron`, …) or a fixed kind (`memory`); never a path|yes|
|`alerts.feed`|`quake`, `solar`, `cme`, `f1`, `bfs`, `paa`|yes|
|`rat.delivery`|Rat message delivery: `whisper`, `chat`, `none` (rejected before a delivery was chosen)|yes|
|`rat.outcome`|how a Rat message ended: `handed_over`, `disabled`, `invalid`, `rate_limited`, `budget`, `unknown_recipient`, `excluded_recipient`, `guard_blocked`, `guard_error`, `recipient_blocks_whispers`, `twitch_error`|yes|
|`rat.guard.category`|guard policy category: `slur`, `threat`, `sexual`, `doxxing`, `harassment`, `other`, `none`; unset when the guard failed|yes|

A new attribute gets a row here in the same change.

# Architecture decision records

An ADR records a decision that is hard to reverse, surprising without context,
and the result of a real trade-off. Read the index before designing in an area.
This format overrides any skill's ADR template; `crates/twitch-1337/tests/adr.rs`
enforces it.

## Format

File `docs/adr/NNNN-slug.md`, next free number. Front matter, based on
[MADR 4](https://adr.github.io/madr/):

| Key | Required | Value |
|---|---|---|
| `status` | yes | `accepted`, `superseded` (needs `superseded-by`), or `deprecated` (no longer applies, nothing replaced it) |
| `date` | yes | Acceptance date `YYYY-MM-DD`; never changes |
| `summary` | yes | The decision in one line; copied into the index |
| `supersedes` / `superseded-by` | no | `[ADR-NNNN, …]`; each link needs its back-link in the other ADR |
| `amends` / `amended-by` | no | `[ADR-NNNN, …]`; same back-link rule |
| `relates` | no | `[ADR-NNNN, "#NNN"]`; one-way. Specs, CONTEXT.md sections and code paths go in the body |

No other keys. The H1 is `# ADR-NNNN: Title`, matching the file name. `##`
sections appear in this order; no others:

| Section | |
|---|---|
| Context | required |
| Decision drivers | optional |
| Considered options | required from number 0021 on |
| Pros and cons of the options | optional, when the comparison isn't obvious |
| Confirmation | optional: the check that enforces the decision |
| Consequences | required |
| Amendments | optional: one `- YYYY-MM-DD (#NNN): what changed` line per in-place edit |

Superseding or amending an ADR edits the old file in the same PR: add the
back-link (and set `status: superseded`). Citing an ADR elsewhere as
`ADR-NNNN` is checked for existence only.

## Template

```md
---
status: accepted
date: YYYY-MM-DD
summary: <the decision in one line>
relates: [ADR-NNNN, "#NNN"]
---

# ADR-NNNN: <Title>

## Context

<2–5 sentences: what forces the decision now?>

## Considered options

1. <option>
2. <option>

## Decision

We use option 1, because <reasons>.

## Consequences

- Good: …
- Bad / accepted cost: …
- Follow-up: …
```

## Index

<!-- adr-index:start -->
| ADR | Status | Summary |
|---|---|---|
| [ADR-0001](0001-emote-breadth-lookup-tool-over-subagent.md) | accepted | On-demand search_emotes tool plus a pinned core set instead of an emote sub-agent |
| [ADR-0002](0002-prompt-templates-as-code.md) | accepted | Prompt templates are baked include_str! constants, with no on-disk overrides |
| [ADR-0003](0003-memory-means-durable-only.md) | accepted | Memory is the durable tier (Soul, Lore, Character Sheets); state is renamed Scratch |
| [ADR-0004](0004-sqlite-for-emote-tracker.md) | accepted | Emote tracker ledger in bundled rusqlite on a dedicated writer thread, with soft-deleted rows |
| [ADR-0005](0005-emote-catalog-ai-fallback.md) | accepted | The tracker owns channel emote membership; AI prefers it and falls back to REST |
| [ADR-0006](0006-persistence-media-defaults.md) | accepted | Pick TOML, RON, markdown, JSONL or SQLite by the shape of the data, simplest first |
| [ADR-0007](0007-ring-only-rustls.md) | superseded by ADR-0020 | rustls with ring only; aws-lc banned |
| [ADR-0008](0008-emote-meanings-in-emotes-db.md) | accepted | Curated Emote Meanings live in emotes.db; AI emote grounding requires the tracker |
| [ADR-0009](0009-migrations-and-deprecations.md) | accepted | Schema upgrades, one-shot imports and compat bridges, marked with grep tags and exit criteria |
| [ADR-0010](0010-decision-profiles.md) | accepted | Decision profiles are an AiProfile kind for OpenRouter's decisions API |
| [ADR-0011](0011-dashboard-server-rendered-with-htmx.md) | accepted | askama renders all HTML; htmx does partial updates under one shared error and session contract |
| [ADR-0012](0012-error-design.md) | accepted | Errors are Rejections, operational failures or bugs; Faults fail fast; each Surface owns its wording |
| [ADR-0013](0013-observability-pipeline.md) | accepted | Logs, traces and metrics over OTLP, one trace per inbound message, per-sink filters |
| [ADR-0014](0014-automated-emote-meanings-with-curated-overrides.md) | accepted | An Emotes agent generates Emote Meanings; curated overrides win per field |
| [ADR-0015](0015-lifecycle-supervision.md) | accepted | TaskSupervisor owns every task; one latched lifecycle state; bounded drain, then a normal abort |
| [ADR-0016](0016-feedback-to-github-issues.md) | accepted | Chat feedback becomes GitHub issues only through Mod Promote/Attach, with viewer text fenced |
| [ADR-0017](0017-ping-cooldowns-in-memory.md) | accepted | Ping and per-user command cooldowns live in memory and reset on restart |
| [ADR-0018](0018-rat-anonymity-guarantee.md) | accepted | No record, log or export ties a Rat Message's sender to its content |
| [ADR-0019](0019-eventsub-whisper-inbox.md) | accepted | Whispers arrive over an EventSub WebSocket client, with no IRC fallback |
| [ADR-0020](0020-aws-lc-rs-post-quantum-tls.md) | accepted | rustls on aws-lc-rs, hybrid post-quantum key exchange first, ring banned |
| [ADR-0021](0021-persist-twitch-user-ids.md) | accepted | Persisted references to Twitch users store the user id; logins are input and display snapshots only |
| [ADR-0022](0022-autonomous-aurora.md) | accepted | Proactive Turns act as Autonomous Aurora, never as the observed viewer |
| [ADR-0023](0023-immutable-container-releases.md) | accepted | Verify one image digest, promote it without rebuilding, and confirm production separately |
| [ADR-0024](0024-damaged-state-files.md) | accepted | A damaged state file stops startup if people would have to recreate its data; any other is set aside |
| [ADR-0025](0025-outbound-http-defaults.md) | accepted | Outbound HTTP is safe by default: body limit, timeout and refused redirects come from one crate; callers name exceptions |
| [ADR-0026](0026-aurora-runs-commands.md) | accepted | Aurora runs chat commands for the viewer who asks, with that viewer's identity but never admin rights |
<!-- adr-index:end -->

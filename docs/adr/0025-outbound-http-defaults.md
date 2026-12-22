---
status: accepted
date: 2026-12-22
summary: "Outbound HTTP is safe by default: body limit, timeout and refused redirects come from one crate; callers name exceptions"
relates: [ADR-0012, ADR-0013, ADR-0015]
---

# ADR-0025: Outbound HTTP is safe by default

## Context

The bot calls about 40 upstreams. The shared HTTP module traced requests, but
left the size limit, timeout and redirect rule to each caller: 23 body reads had
no limit, and 29 of 39 clients followed redirects to any host. #948, #961, #975,
#981 and #987 each fixed one caller, and nothing stopped the next one.

`reqwest` strips `Authorization` on a cross-host redirect, but not a key in a
custom header.

## Considered options

1. Safe defaults in one module; callers name exceptions, a lint blocks clients
   built elsewhere.
2. Every caller must state a timeout and a limit.
3. Fix the gaps and leave the module alone.

## Decision

Option 1. The rules live in `crates/outbound`, because `llm` makes requests too
and cannot depend on `core`. It offers functions around `reqwest`'s own types,
not a wrapper client. Each upstream keeps its own error type (ADR-0012).

| Rule | Default | Exceptions |
|---|---|---|
| Body limit, decompressed | 4 MiB | 8 or 16 MiB where an upstream answers with more, e.g. Repology; limits on content a viewer chose |
| Timeout | 10 s | whatever a client needs; LLM calls use their Profile's |
| Redirects | refused, as an error | RDAP, link correction, GitHub (it answers 301 for a transferred issue), and the guarded client for viewer and model links |
| Retry | none | one, for pronouns, adsbdb, RDAP and Helix user lookups |

**A retry** is a single one, for a GET that failed to connect or got a 502, 503
or 504. Never after a timeout (the viewer already waited) or a 429, never for a
write (it could be sent or billed twice), never where a quota counts requests.

**No shared backoff or rate limiter.** Long-running loops own their backoff,
because it is tied to reconnecting and skipping work. A 429 needs a different
answer per upstream: ADS-B parks the provider, Volanta waits for `Retry-After`,
DHL tells the viewer, Repology spaces requests before sending.

The package name starts with `twitch-1337` so that log and trace filters, which
match by prefix and can be overridden in `settings.ron`, include its spans.

## Consequences

- Good: a new upstream is limited without anyone thinking of it, and each
  exception is visible at its caller.
- Good: the limits are tested once, not per upstream.
- Accepted cost: an upstream that moves behind a redirect stops working until
  its address is updated.
- Accepted cost: an answer over 4 MiB fails until its caller names a limit.
- Follow-up: the rules arrive in three releases. The crate and the body limit
  come first, then timeouts, redirects and the lint, then the retry.

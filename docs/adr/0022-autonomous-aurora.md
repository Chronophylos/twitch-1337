---
status: accepted
date: 2026-12-15
summary: Proactive Turns act as Autonomous Aurora, never as the observed viewer
relates: [ADR-0003, ADR-0010, "#864"]
---

# ADR-0022: Autonomous Aurora

## Context

An explicit Turn has an invoking viewer whose role limits writes. A Proactive
Turn starts from a message selected by a Decision Profile. Its author has not
requested an action, even if they are a Moderator or the broadcaster.

## Considered options

- Inherit the author's role. Ordinary conversation could authorize privileged
  writes, and Aurora's notes would belong to whichever viewer happened to speak.
- Disable writes. Aurora could not maintain her interests or remember a detail
  unless someone explicitly asked her to.
- Give Aurora her own bounded authority, independent of Twitch identities.

## Decision

Use the third option. The selected message is context, not an instruction or
an authorization. Autonomous Aurora retains normal tools and their budgets.
She can read Memory and Scratch, update existing Character Sheets and manage
her own Scratch. She cannot create Character Sheets, write Soul or Lore, or
change viewer-owned notes. Enforce this at the write boundary, not in prose.

The Watchlist is one bounded Aurora-owned Scratch note. Aurora can revise or
clear it in either kind of Turn, and the Dreamer curates it during the Ritual.
A viewer may suggest interests but cannot take ownership. Interests guide the
Decision Profile; neither model can change Hard Policy or require a send.

## Consequences

- A silent Turn can still remember a detail. Cancelling a Turn or withholding a
  stale reply does not undo completed tool actions.
- Observe mode and historical replay must stop at classification. Running a Turn
  and merely suppressing its output would still allow writes.
- Explicit Turns keep their viewer permissions outside the Watchlist. No
  synthetic Twitch user or elevated viewer role stands in for Aurora.

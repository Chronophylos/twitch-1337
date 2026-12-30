---
status: accepted
date: 2026-12-15
summary: Proactive Turns act as Autonomous Aurora, never as the observed viewer
relates: [ADR-0003, ADR-0010, ADR-0026, "#864"]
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

## Amendments

- 2026-12-30 (#864): "normal tools" leaves out the tools that act as the viewer who asked or on something of theirs: `run_command`, `set_reminder`, `track_flight`, `untrack_flight` and `set_flight_ping`. They would charge or credit the author of the selected message, and what they start is posted later, outside Hard Policy. Giving Aurora her own Reminders and Tracked Flights would need new ownership rules for the same problem. A Proactive Turn is not offered them, and a call anyway is refused. Every tool states this in `ToolRules::needs_viewer`.
- 2026-12-30 (#864): the Watchlist is the Scratch note `aurora-watchlist` with `created_by: aurora`. A note someone else made under that name is not the Watchlist, and Aurora cannot overwrite it. Mods edit or delete hers on the dashboard, but cannot start one.
- 2026-12-30 (#864): two limits on what a Proactive Turn reads and changes. She only updates Character Sheets that were in this Turn's prompt, because she would otherwise replace text she has not seen. The Turn gets no Recap: a Recap Note paraphrases many lines, so what a mod removed cannot be taken out of it. For the same reason Recent Chat, `search_chat` and `search_chat_archive` leave out removed lines there, and any removal stops a running Proactive Turn.
- 2026-12-30 (#864): the cooldown also starts when Twitch refuses a proactive message, which goes beyond #864: there only successful sends start it. Otherwise an account in a timeout would pay for a Turn with every batch, up to the hourly limit, for as long as the timeout lasts. The daily count still ignores a refused message.
- 2026-12-30 (#864): the Watchlist follows the rule for Character Sheets: no Turn and no Ritual writes or deletes it if its text was not in the prompt, because it did not fit, is over its limit or is damaged. Mods can still edit or delete it on the dashboard.

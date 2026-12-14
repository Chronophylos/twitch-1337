---
status: accepted
date: 2026-12-14
summary: Persisted references to Twitch users store the user id; logins are input and display snapshots only
relates: [ADR-0006, ADR-0009, ADR-0017, ADR-0018, "#876"]
---

# ADR-0021: Persist Twitch user ids, not logins

## Context

Twitch logins change on rename, and a freed login can be claimed by someone
else; the user id never changes. The stores disagree today: Character Sheets
(`users/<id>.md`), the Feedback Inbox and emote usage events key by id, while
ping members, `leaderboard.ron`, `hall_of_shame.ron`, a Tracked Flight's owner
and the `twitch` settings lists (`hidden_admins`, `viewer_allowlist`,
`emote_usage_deny_list`) key by login. A login-keyed record follows the name,
not the person: a rename orphans a leaderboard entry or a ping membership, and
whoever takes the old name inherits it, including admin rights. Reminders
(#876) are the next store that needs a rule.

## Considered options

1. Key persisted user references by user id; store the login only as a
   display snapshot.
2. Key by lowercase login (the IRC-native identifier), accept rename drift.
3. Decide per store.

## Decision

We use option 1, because ownership, permissions and records must follow the
person, and option 3 is the status quo that produced the drift above.

- Any record written to `$DATA_DIR` that identifies a Twitch user stores the
  user id, and all equality, ownership, permission, cap and dedupe checks
  compare ids.
- A login may be stored next to the id as a snapshot for display. Where the
  shown name must be current (an `@` mention), resolve id → login through Helix
  at the point of use and fall back to the snapshot when that fails.
- People keep typing logins (chat arguments, dashboard fields). The login is
  resolved to an id at that boundary: on the command, or on dashboard save. An
  unknown login is rejected there, never stored.
- Existing login-keyed stores migrate to ids under ADR-0009 (one-shot import
  resolving logins via Helix, with an exit criterion), each tracked by its own
  issue.

Not covered: the Rat stores no user identity at all (ADR-0018); in-memory
state such as cooldowns (ADR-0017) is not persisted; log, span and metric
fields follow ADR-0013.

## Consequences

- Good: renames keep records, memberships and rights with the same person; a
  recycled login inherits nothing.
- Good: one rule for new stores instead of a per-feature choice.
- Bad / accepted cost: writing a record for another user needs a Helix lookup,
  so that path fails when Helix is down or unconfigured; showing a current name
  costs a Helix call or shows a stale snapshot.
- Bad / accepted cost: hand-reading a store shows ids, not names, unless it
  keeps the snapshot.
- Follow-up: migration issues #877 (ping members), #878 (1337 leaderboard
  and hall of shame), #879 (Tracked Flight owner) and #880 (`twitch` settings
  login lists).

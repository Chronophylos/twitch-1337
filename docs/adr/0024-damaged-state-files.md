---
status: accepted
date: 2026-12-22
summary: A damaged state file stops startup if people would have to recreate its data; any other is set aside
amends: [ADR-0006]
relates: [ADR-0009, ADR-0012, ADR-0023, "#985"]
---

# ADR-0024: Damaged state files refuse startup or are set aside

## Context

Fourteen RON files under `$DATA_DIR` hold runtime state. Each store had its own
answer to a file that does not load: refuse to start, rename it, fall back to
`config.toml`, or start empty and let the next save overwrite it. The last one
silently destroys data.

A file is damaged in two likely ways. A release changes a format and cannot
read the old file, or the host crashes before a save reaches the disk. Every
merge deploys, and a release counts as working once `/healthz` answers
(ADR-0023). A bot that starts without its data therefore confirms a release
that lost it.

## Considered options

1. Two classes: refuse to start for data people made, set the rest aside.
2. Always start and set every damaged file aside.
3. Always refuse.

## Decision

Option 1. No damaged file is ever overwritten.

**Refuse** if people would have to recreate the data by hand or cannot recreate
it at all: `settings`, `pings`, `reminders`, `feedback`, `leaderboard`,
`hall_of_shame`, `race_history`, `landings`, `leaderboard_seasons`. The release
is not confirmed, and a rollback finds the file untouched. An entry that parses
but breaks a rule also refuses, and the error names it; entries are never
dropped one by one.

**Set aside** if the data expires, refills or can be fetched again: `flights`,
`volanta`, `alerts`, `schedule_runtime`, `sessions`, `whisper_recipients`,
`chat-recap`, `token`. The file is renamed to `<name>.quarantine-<unix_ts>`, one
`error` line is logged, and the store starts empty. If the rename fails, the bot
stops. Files set aside are never deleted automatically.

Two exceptions:

- A `settings.ron` knob outside its range falls back to its own default, and a
  `settings.ron` from a newer release is left alone and read-only. Otherwise a
  rollback could fail to start.
- `token.ron` is read on every credential use. A failed read is an error the
  next use retries; only a file that does not parse is set aside.

**Saves are synced to disk** before the rename, so a host crash leaves the old
or the new file, never a truncated one. The directory is not synced: a crash can
lose the latest save.

**No version numbers** outside `settings.ron`. Instead, a change to what stored
data means must make older releases fail to parse the file. After the switch to
user ids (ADR-0021), an older release would still have parsed `leaderboard.ron`
and mixed logins into it. New optional fields need nothing special.

`util::persist` owns reading, setting aside and writing. Each store keeps its own
lock and decides what happens to a change whose save fails, because those
answers differ for good reasons.

## Consequences

- Good: losing data takes a deliberate step, and a release that cannot read
  existing data never counts as working.
- Accepted cost: one damaged or invalid refusing file keeps the whole bot
  offline until a rollback or a repair on the host.
- Accepted cost: tightening a rule for stored entries needs a plan for the
  existing ones, or the release does not start.
- Accepted cost: after a rollback across a breaking format change, the bot
  refuses to start until it goes forward again or the migration's backup
  (ADR-0009) is restored.

## Amendments

- 2026-12-24 (#1045): `race_history` and `landings` join the refuse list, because a past 13:37 window or landing grade cannot be recreated.
- 2026-12-24 (#1046): `leaderboard_seasons` refuses startup, because nobody can recreate a finished 1337 season.
- 2026-12-30 (#864): `aurora_daily` is set aside, but does not start empty. It holds how many unasked messages Aurora sent today, and starting at zero would allow a full day's messages again. After damage, or with a date more than one day ahead, the current day counts as used up. A save that fails means no message.

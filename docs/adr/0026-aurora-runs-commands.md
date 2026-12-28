---
status: accepted
date: 2026-12-24
summary: Aurora runs chat commands for the viewer who asks, with that viewer's identity but never admin rights
relates: [ADR-0012, ADR-0022]
---

# ADR-0026: Aurora runs commands for viewers

## Context

Viewers ask Aurora for things a chat command already does, such as joining a
ping or tracking a flight. Each such request needed its own tool, or she could
only name the command. A general tool closes that gap, but the model reads
untrusted text (web pages, chat, command output), so a prompt injection could
make it run a command the viewer never asked for.

## Considered options

1. Run commands with the viewer's full rights. A mod could manage pings by
   asking, but an injected line in a mod's Turn could suspend commands or
   delete pings.
2. Run commands with the viewer's identity and only the rights everyone has.
3. No general tool; keep adding a dedicated tool per command.

## Decision

Option 2. `run_command` takes a chat line and resolves its trigger like the
dispatcher does. Limits and ownership are those of the viewer who started the
Turn, so they can stop tracking their own flight. Per-user cooldowns do not
apply (`CommandContext::try_acquire_cooldown`): one request can need several
commands. The `!ai` cooldown and the limit per Turn bound it instead. A Ping
keeps its cooldown, because that protects the people it mentions.

- **Rights.** Permission in the catalog is per command, but some open commands
  have mod-only subcommands or let mods change other people's things. Every
  admin check therefore goes through `CommandContext::is_admin`, which is
  always false in a delegated run. That covers hidden admins, who are matched
  by user id and have no badge. Commands marked mod-only are refused outright.
- **No nesting.** `!ai` and `@grok` are refused, and so are suspended and
  disabled commands. A Turn runs at most six commands, whichever tool asks for
  them, so a refused one can be corrected and run again. At most three of them
  may be `!track`, because each can cost an Aviationstack request.
- **Output.** Replies go to the model instead of chat, also when another task
  such as the flight tracker answers. A line meant for the channel, such as a
  ping's mentions, is still posted. The tool result says which of these
  happened, or that the command answered nothing.
- **Scope.** Aurora only. Grok does not get the tool. A Proactive Turn has no
  viewer who asked, so it cannot run commands (ADR-0022).

Dedicated tools stay: their typed arguments and results serve the model better.

## Consequences

- Good: a new command works through Aurora without a tool of its own.
- Good: the worst an injection can do is what any viewer can do by typing, in
  the name of the viewer who started the Turn, only without the wait between
  commands.
- Accepted cost: mods have to type mod commands themselves.
- Accepted cost: a command must use `CommandContext::is_admin` for admin checks
  and `ChatSender` for answers. One that answers another way has to report it.
- Accepted cost: without its cooldown, `!track` through Aurora can use up the
  Aviationstack free plan (100 requests a month) faster than typing it. The
  limit of three per Turn slows that down but does not prevent it.

## Amendments

- 2026-12-24 (#1057): `!news` is gone, and with it the only command that answered by whisper; the tool result no longer has a note for that.
- 2026-12-25 (#1062): a delegated run skips the viewer's per-user cooldowns and a Turn may run six commands instead of three, because one request can need several commands or a second try. `track_flight` and `untrack_flight` run their commands the same way and count towards the six; at most three may be `!track`. `set_flight_ping` has no chat command to run, so it asks the tracker directly; only the flight's owner can change the ping, not a mod.

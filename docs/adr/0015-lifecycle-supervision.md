---
status: accepted
date: 2026-11-23
summary: TaskSupervisor owns every task; one latched lifecycle state; bounded drain, then a normal abort
---

# ADR-0015: Lifecycle supervision — one owner for every task

## Context

The 2026-09-23 architecture review found the runtime's shutdown knowledge
scattered. `HandlerSet` claimed to own the handler tasks but dropped the
transcript tap and Ritual handles. Schedule children were cancelled but not
joined. A `Notify` could miss a waiter. SIGTERM was not wired, though Docker
sends it. A handler exit did not stop the web task or fail the process. The
fix landed piece by piece; this ADR records the design so new tasks follow it.

This ADR records the design implemented from [`2026-09-23-candidate-08-lifecycle-supervision-design.md`](https://github.com/Chronophylos/twitch-1337/blob/ecb970e4cc72da405e28297589a77c11052edd92/docs/superpowers/specs/2026-09-23-candidate-08-lifecycle-supervision-design.md) and [`2026-09-23-candidate-09-command-execution-design.md`](https://github.com/Chronophylos/twitch-1337/blob/ecb970e4cc72da405e28297589a77c11052edd92/docs/superpowers/specs/2026-09-23-candidate-09-command-execution-design.md); code in `crates/core/src/lifecycle.rs`.

## Decision

1. **One latched state.** `Lifecycle` holds a `watch` state,
   `Running → GracefulStop | Faulted → Stopped`. Every application task gets a
   clone. A stop request latches for current and future observers, and
   `wait_for_cancellation` reads before it waits, so no request is missed. A
   `CancellationToken` carries the same signal to code that only needs that.
2. **One owner.** `TaskSupervisor` (in `run_bot`) spawns or adopts every
   long-running top-level task by name: handlers, the transcript tap, the
   Dreamer Ritual, the web server, the emotes agent. A detached
   `tokio::spawn` for application work is a bug.
3. **Nested work is registered too.** A task that owns children uses a
   `TaskGroup`. Its handles also go into the lifecycle's global
   `ChildTaskRegistry`, so the supervisor can abort and join the whole
   descendant graph even after a parent future was dropped. Schedule children
   and the command execution manager's groups (`active`, `blocking`,
   `children`) are joined, never only cancelled. A changed schedule is
   cancelled, joined, and only then replaced.
4. **Any unexpected exit Faults.** A top-level task that returns, errors or
   panics while the lifecycle is `Running` moves it to `Faulted`. This is
   ADR-0012's fail-fast rule: the process exits non-zero and the container
   restarts it.
5. **Bounded drain, then abort.** On stop, the supervisor first asks for
   cooperative cancellation and joins everything within `DRAIN_TIMEOUT`
   (5 s). Work that is still running is then aborted and joined. That is a
   normal end of a stop, not a Fault: a `warn` names the aborted tasks, and
   the goodbye and exit code stay those of a graceful stop. A panic or error
   during the drain still Faults. Blocking closures cannot be aborted, so
   their own bounds must keep them short (see `GENERATION_DEADLINE` for
   random flights).
6. **Finalizers run last.** Ordered cleanup registered with
   `register_finalizer` runs only after every task and descendant has been
   joined: the shutdown announce, then closing and joining the emote SQLite
   writer. A finalizer error Faults the run. `Stopped` is entered only after
   all of this.
7. **Both signals, one request.** `main.rs` turns Ctrl-C and SIGTERM into the
   single graceful-stop request for `run_bot`. A signal registration failure
   still drains `run_bot` before the process reports it.

## Consequences

- A new long-running task must be registered with the supervisor, or in a
  `TaskGroup` under a registered parent. Otherwise it outlives the runtime.
- A wait that ignores the stop makes it take 5 s longer. Race waits that can be
  long (a remote service, a sleep) against `wait_for_cancellation`. A task with
  work to do at the end, such as a final save, must race all of them: an
  aborted task never gets there.
- Short local steps need no check for a stop. They have the drain window to
  finish, and an early return loses their result: the 1337 handler used to
  drop the day's records that way.
- Integration tests stay strict: `TestBot::shutdown` panics when a stop uses
  up the drain window.
- `crates/core/src/commands/execution.rs` tests prove the graceful drain
  waits for an in-flight command and for a blocking child that outlives its
  command, and `schedule_runner.rs` tests prove shutdown cancels and then
  joins every schedule child.

## Amendments

- 2026-12-22 (#1000): decision 5, aborting leftover work no longer Faults the run, because every forgotten wait had made a normal deploy end in a crash message. Dropping all waits at once unless marked was rejected: a forgotten mark would lose data silently, a forgotten wait only costs time.

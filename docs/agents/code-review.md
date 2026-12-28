# Code review

Review `git diff origin/main...HEAD` plus uncommitted changes, or the PR you were given. Read the callers of every changed function, the module header and the ADRs for the area. [AGENTS.md](../../AGENTS.md) is the baseline; this file lists what tests and clippy miss.

## Always

- **Approach:** does a helper already exist? Would a simpler design remove this code? Does it fix the cause or a symptom?
- **Moved code:** compare old and new for lost log lines, error handling, `select!` arms and startup checks. Did one `match` keep two things in sync before?
- **Comments:** cut off, stale, or attached to the wrong item.
- **Tests:** would the new test fail without the change?
- **PR text:** does it match the diff, including "After merge"?

## By area

- **Tasks and handlers:** an unexpected exit is noticed. Shutdown can finish: nobody still holds the `Arc` or sender it waits for. Slow I/O does not block startup or command intake.
- **Settings:** one operation reads one snapshot. Old `settings.ron` files still load.
- **Stored data:** a failed load, rename or write never leads to saving over the original. File names cannot collide. A rollback keeps the data directory, so consider the previous release reading the new file.
- **AI:** every `ToolRules` value is right. Viewer-steered text stays out of the system message.
- **Aviation and other upstreams:** rate limits hold with many flights. Missing data is not "landed", "not found" or zero.
- **Web:** each route has the right permission. Public pages expose nothing new by accident.
- **Rat:** no log, span, metric or record links a sender to a message.

## Report

Every finding needs file and line, the situation that breaks, the result and the smallest fix. No concrete case, no finding.

Group findings as **Blocking**, **Should fix** and **Nit**, then say what you did not check.

Report in the conversation. Post to GitHub only when asked, signed as reviewer.

# AGENTS.md

Feature behaviour is documented in each module's `//!` header and in `docs/adr/`; domain terms in `CONTEXT.md`. Read the module header before changing a feature, and `docs/adr/README.md` (index plus ADR format, which overrides any skill's ADR template) before designing in an area. This file holds only what applies across the repo.

## Working style

These bias toward caution over speed; for trivial tasks, use judgment.

**Think before coding.** Don't assume, don't hide confusion, surface tradeoffs.
- State your assumptions explicitly. If uncertain, ask.
- If multiple interpretations exist, present them; don't pick silently.
- If a simpler approach exists, say so. Push back when warranted.
- If something is unclear, stop, name what's confusing, and ask.
- Ask about unclear requirements, not routine steps: committing, pushing, and opening a PR need no confirmation.

**Simplicity first.** Minimum code that solves the problem, nothing speculative.
- No features beyond what was asked, no abstractions for single-use code, no unrequested flexibility or configurability.
- No error handling for impossible scenarios.
- If you write 200 lines and it could be 50, rewrite it. Would a senior engineer call it overcomplicated? Then simplify.

**Surgical changes.** Touch only what you must; clean up only your own mess.
- Don't "improve" adjacent code, comments, or formatting, and don't refactor what isn't broken. Match existing style.
- Unrelated dead code: mention it, don't delete it. Do remove imports, variables, and functions that *your* change made unused.
- Every changed line should trace directly to the request.

**Code comments.** Only where the code cannot show the why; usually 1-2 lines, in short, simple sentences.
- Break lines between sentences, never inside one. Leave comments you are not changing as they are.
- ASCII only (`-`, `->`, `...`). User-facing text and docs are exempt.
- Write for a future reader: no "as requested", no review finding numbers. An issue link may support a reason, not replace it.
- When you move or delete code, check that each comment still sits on the item it describes.

**Goal-driven execution.** Define success criteria and loop until verified.
- Turn tasks into checks: "fix the bug" → write a test that reproduces it, then make it pass; "refactor X" or a feature change → existing tests pass before and after (see Testing for when to add one).
- For multi-step tasks, state a brief plan with a verification per step (`1. [step] → verify: [check]`).

## Project

Rust Twitch IRC bot for one channel: chat commands, AI agents (Aurora, Grok) with long-term memory, aviation and alert feeds, and an Axum dashboard for mods. One persistent IRC connection; a broadcast channel routes every inbound message to independent handler tasks.

The command catalog is the single source for `!help`, `/commands`, `/commands.json` (`docs/commands-json.md`) and the AI `list_commands` tool: every `Command` supplies `description`/`usage`/`permission`, aliases go in `aliases()`, and the catalog's `lookup` is the one trigger/alias resolver.

## Crate layout

| Crate | Role |
|---|---|
| `crates/core` | Bot logic: IRC handlers, commands, aviation, AI memory, pings, schedules, config/settings types |
| `crates/data` (`twitch-1337-data`) | Baked assets under `assets/` (location CSVs, prompts, flight-plan DB); `build.rs` bakes committed files only, no network at build time |
| `crates/random-flight` | Geo, route selection, flight-plan math |
| `crates/settings-derive` | `#[derive(Knobs)]` proc macro for the settings knob table |
| `crates/llm` | LLM backends, agent loop, tool calling |
| `crates/outbound` (`twitch-1337-outbound`) | Rules for every outbound HTTP request: timeout, redirects, client span, body limit |
| `crates/web` | Axum dashboard, routes, templates, auth |
| `crates/replay` | `aurora-replay`, a developer CLI that judges old Transcripts for proactive Aurora; never in the image |
| `crates/twitch-1337` | Binary entrypoint, builds `Services`, calls `run_bot`; holds `config.toml.example` |

Shared state flows through `Services` (`crates/core/src/lib.rs`); no ad-hoc globals across crates.

## Commands

```bash
# CI gate — run in order before claiming Rust work done; fix failures before committing
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace   # `cargo test --workspace` if nextest is missing
cargo deny check                # when touching deps
```

| Command | Use |
|---|---|
| `just dev` | Full bot + dashboard on the shared dev-data (see Data dir), debug logging, `dev-login` OAuth bypass |
| `just dev-web` | Dashboard only (no IRC) on `:8761` |
| `just dev-web-watch` | Same with `cargo watch` + livereload |
| `just e2e` | Browser e2e (chromedriver + version-matched Chrome) |

Prefer `just` recipes over hand-rolled cargo invocations. In a worktree run `just dev-web 127.0.0.1:8762` (recipe parameters are positional) beside the main checkout; both use the main checkout's `dev-data`. Open `/_dev/login` once to mint a mod session (`dev-login` feature only). `RUST_LOG=debug` shows all IRC + handler activity, `trace` every `ServerMessage`.

## Agent workflow

**Branches and worktrees.** Never commit on `main`, never push `main`. Every change lands via PR from a new branch, worked in a git worktree under `.worktrees/` (gitignored), folder named after the branch:

```bash
git fetch origin main
git worktree add .worktrees/fix-pings-data-dir -b fix/pings-data-dir origin/main
```

Branch prefixes: `feature/`, `spec/`, `fix/`, `refactor/`, `build/` (CI, deps, Docker), `docs/` (docs-only); kebab-case slug. Tiny follow-ups in an already-open worktree branch are fine; anything new gets a worktree.

**Commits.** Commit on your own after each logical task, fix, or review item, `cargo fmt` changes included. [Conventional Commits](https://www.conventionalcommits.org/) `type(scope): subject` (`feat`, `fix`, `refactor`, `test`, `docs`, `chore`, `ci`, `perf`), written as **feral subject, serious body**:

- **Subject**: maximum unhinged gen-z / brainrot. Lowercase, slang pile-up, memes. If a sober engineer would write it, rewrite it dumber. Emoji encouraged (`died` → 💀).
- **Body**: crisp professional prose — what changed, why, trade-offs. Zero slang.

Example:

```
fix(chat): bestie the websocket literally ate shit and 💀

The handler assumed every inbound message included a user ID. Anonymous
viewer messages omitted the field and caused a panic in the parser.
Guard the optional field and skip processing when absent.

Assisted-by: Claude Code (Opus 5.6)
```

Too tame, rewrite: `fix(auth): improve token refresh handling`, anything a changelog bot would write. End commits you write with `Assisted-by: <tool> (<model>)`; `Co-authored-by:` is for humans. No `--no-verify`, no secrets, no amend unless explicitly allowed.

**Reviews.** Before opening a PR, and whenever you are asked for a review, follow [docs/agents/code-review.md](docs/agents/code-review.md). Fix what it finds in your own change before pushing.

**Pull requests.** Run the CI gate, `git push -u origin HEAD`, `gh pr create` with a body that follows [the PR template](.github/pull_request_template.md) (`--body` and `--body-file` don't load it). The title is a brainrot commit subject (squash merge uses it). Labels via `gh pr edit`: exactly one `type:` plus any matching `system:` (tables in [CONTRIBUTING.md](CONTRIBUTING.md)). Never merge unless the maintainer asks; then use `gh pr merge <n> --auto --squash`, which waits only for the required checks. Rebase only for a conflict or a needed change, not for being behind. After merging, check `CI` on `main`; fix or revert a red one before merging more. CI, release, and Dependabot details: CONTRIBUTING.md § CI and releases.

**Signatures.** All agents post through the maintainer's account, so end every PR description, issue, comment, and review you write on GitHub with `— <tool> (<model>), <role>` as the last line, e.g. `— Claude Code (Opus 5.6), reviewer`. The role is a word or two for what you are doing in that post. The signature is the only footer: no "Generated with" lines, no session links. Bot commands such as `@dependabot rebase` stay unsigned.

**Never commit** (gitignored — never force-add; check `git status`): `.env*`, local `config.toml`, runtime `*.ron`, `emotes.db*`, `./dev-data/`, `./prod-data/`, `/data/`, `.worktrees/`.

**Release.** Every merge to `main` that touches the image or `compose.yaml` deploys to production once its checks pass (CONTRIBUTING.md § Releases, ADR-0023). No version tags, no changelog; the workspace version stays `0.0.0` — never bump it. Preserve the `GIT_SHA` / build-number injection when changing Docker or CI build args.

## Config and settings

Two homes, never both:

- **`config.toml`** (schema + defaults in `crates/twitch-1337/config.toml.example`, the source of truth): secrets and anything needed before the dashboard exists. Config structs are `Deserialize`-only, secrets are `SecretString` — never derive `Serialize`. An optional section's presence usually enables a feature (registers a command or AI tool); adding or removing one needs a restart.
- **`settings.ron`** (`$DATA_DIR`, edited on the dashboard): every runtime knob. Most apply live via the `SettingsHandle` change-`Notify`; startup-only ones carry `#[knob(restart)]`.

AI profiles (`ai.profiles`, `/ai-profiles`) store a key *name* from `[ai.keys]`, never the secret. Clients are resolved per call through `LlmRegistry` (`crates/core/src/llm_factory.rs`), so profile edits apply on the next turn.

**Adding a knob.** Declare it once on the effective struct in `crates/core/src/settings/` with `#[derive(Knobs)]` (runtime in `settings/knob.rs`): the field (plus `#[knob(min = .., max = ..)]`, `#[knob(restart)]` as needed), its default, and a row in the card template calling a `_macros.html` row macro with `self.knob("<dotted.path>")`. The form `name` is the dotted path; cross-field checks go in `validation.rs`. A route test fails if a knob has no row or a row posts an unknown name. Tightening `min`/`max` is safe: an out-of-range stored value falls back to its default.

**Settings rows** follow the contract in the `_macros.html` header: label is always `k.label()`, never the dotted path; free-text rows default to `row-wide`; units go inside the control box. Route tests and the e2e alignment check enforce this.

## Data dir

All runtime files live under `$DATA_DIR` (default `/var/lib/twitch-1337`, Docker `/data`); use `get_data_dir().join(...)`, never relative paths. Persist through `util::persist` (tmp, sync, rename) and load RON state with `load_or_refuse` for data people made and `load_or_set_aside` for the rest (ADR-0024); files holding credentials (`token*.ron`, `sessions.ron`) use `atomic_save_ron_private_async` (`0600`). Prompt templates are not here: they are baked from `crates/data/assets/prompts/` (see `docs/ai-prompts.md`).

**dev-data.** `just dev`, `dev-web` and `dev-web-watch` all use the main checkout's `dev-data/`, worktrees included (another dir: `just dev_data=/path dev-web`; an exported `DATA_DIR` is ignored). Settings, pings, schedules, memory and AI profiles: edit on the dashboard. `leaderboard.ron` (with `leaderboard_seasons.ron`), `feedback.ron` and `emotes.db` are written only by a running bot; hand edits need a `dev-web` restart. `dev-web` shows `twitch_1337_web::fixtures` for any of those three that is missing (an empty `emotes.db` counts as missing), and always for flights and `/commands` (the Volanta table needs Volanta on and a watchlist in Settings); fixtures live in a temp dir, so seeding never writes dev-data. Delete a file to get its page back to fixtures.

## Architecture invariants

- Scheduling and display use `Europe/Berlin` (`util::BERLIN`, `util::to_berlin`). Time is `jiff` (with `tzdb-bundle-always`, since the image is `FROM scratch`); no `chrono`.
- Broadcast capacity 100; lagging handlers get `RecvError::Lagged` and continue. Items are `Inbound { msg, span }`: open `inbound.handler_span("<name>")` only after the filter matches, and keep `msg`, never the `Inbound`, in anything that outlives one handler run.
- Our own AI accounts' messages come back over the broadcast. Handlers call `inbound.origin().await` at the point of use (never earlier) and ask the returned `ChatOrigin`; they never query `EchoGuard` directly (`twitch/echo.rs`).
- Fail-fast (ADR-0012): any unexpected task exit or panic ends the runtime and the bot restarts. Operational failures are handled inside their task and never panic; `bail!` only at startup. A failed optional upstream client disables its feature, never aborts.
- Task ownership (ADR-0015, `lifecycle.rs`): every long-running task is spawned or adopted by `TaskSupervisor` or a `TaskGroup`, never a detached `tokio::spawn`. Race long waits (remote I/O, sleeps) against `wait_for_cancellation`; one that ignores it is aborted after 5 s, so a stop takes longer and that task skips its final work. Don't add `is_cancelled` checks between short local steps: they finish within the drain window, and returning early loses their result.
- Outbound HTTP goes through `crates/outbound` (ADR-0025). Clients start from `client()` (10 s timeout, redirects refused; clippy blocks `reqwest::Client::new`/`builder`), requests go out with `send_traced`, and `json`/`text`/`bytes` stop at 4 MiB. An upstream that needs more overrides the one value (`.timeout`, `.redirect`, `read_capped`).
- Chat output: reject control characters in user-supplied templates (CR/LF would split PRIVMSG).
- The Rat is fully anonymous (ADR-0018): no record may tie a sender to a message, and the Rat's own spans, logs and metrics hold no sender or recipient id/login and no message text (only the guard's prompt has the text). The public line of a Chat Delivery is ordinary Chat History, without its sender.
- Viewer text reaches GitHub only via a Mod's Promote/Attach, fenced, never as title or body (ADR-0016).
- AI memory (ADR-0003, `ai/memory/`): SOUL.md is dreamer-only; the model never mints `users/<id>.md` ids. Viewer-steered content (Recap, Scratch, the Ritual's Transcript) is never placed in the system message.

## Gotchas

- `twitch_irc::irc!` needs a standalone `use twitch_irc::irc;`, not a braced import.
- Imports: `use x::prelude::*;` is banned (CI step "no prelude glob imports"); import the traits by name, `use x::Trait as _;`. Avoid other `::*` globs too; `use super::*;` in a test module is fine.
- Request/response on broadcast (e.g. PING/PONG): subscribe BEFORE send.
- Clippy is strict (`-D warnings` + `[workspace.lints.clippy]`). Suppress with `#[expect(lint, reason = "...")]` (stale ones fail). Item dead only outside tests: `#[cfg_attr(not(test), expect(...))]`. Plain `#![allow]` only in test helpers shared across test binaries.
- Unused normal/build deps fail the build (`[workspace.lints.cargo]`); CI's `cargo machete` covers dev-deps.
- `.cargo/config.toml` sets `global-min-publish-age = "7 days"`: `cargo update`/`cargo add` only pick versions at least 7 days old.
- Panics are lint-denied outside tests (ADR-0012): `unwrap_used`, `expect_used`, `panic`, `map_err_ignore`, `let_underscore_must_use`, `let_underscore_future`. A surviving site needs `#[expect(clippy::…, reason = "<invariant>")]`, only for an invariant the code proves or baked data — never external input, I/O, or settings. Sends to a receiver that may have hung up: `tx.send(x).ok();`. Sync mutexes are `parking_lot`. `allow-*-in-tests` exempts only `#[test]` fns, so each integration-test crate root keeps a `#![expect(clippy::unwrap_used, …)]` for its helpers.
- Errors (ADR-0012): typed `thiserror` enum when a caller branches on the cause, `eyre` + `wrap_err` otherwise. `Display` is for logs; Chat, Dashboard, and Model words come from per-surface `match`es, never `to_string()` or string matching. Keep `#[source]` chains; no `map_err(|_| …)` on operational causes.
- Chat and tool-result wording lives in one `pub mod msg` per module, after the `use` block: `pub const` for fixed text, `pub fn … -> String` with placeholders (a feature with emote-dependent lines may use a dedicated wording module instead, e.g. `council::rat::messages`). Code and tests reference it; tests never copy the literal. `say_in_reply_to` replies arrive with a `. ` prefix, so assert with `ends_with`/`contains`.
- Before changing dashboard styles or adding a component, read [docs/design-system.md](docs/design-system.md).
- Before changing chat replies, help, dashboard text or tool-result wording, read [docs/writing.md](docs/writing.md). Utility chat and public help use German; the mod dashboard uses English. Agent voices remain governed by their prompts. Reuse domain terms from `CONTEXT.md`.
- Log an error once, where it is handled, with `?error` not `%error`. Deliberate ignores match the benign case (`ErrorKind::NotFound`).
- Signals follow `docs/observability.md` and ADR-0013: `info` is a state change and never scales with chat volume; `#[instrument(skip_all, fields(...))]` only; no span on a run-forever loop; RED metrics come from spans. "Telemetry" means aircraft state only.
- TLS is rustls + **aws-lc-rs** only (ADR-0020; no OpenSSL, no ring), offering hybrid post-quantum key exchange first; call `install_crypto_provider()` before any TLS client. `mimalloc` is set in the binary's `main.rs` only. Release keeps unwinding (no `panic = "abort"`).

## Adding a handler

Handlers live in `crates/core/src/twitch/handlers/`, spawned from `spawn.rs::spawn_handlers`, which owns every `JoinHandle` and the shutdown `select!`. Each is generic over `<T: Transport, L: LoginCredentials>` so tests can use a fake transport, receives `Arc<Services>` and destructures what it uses at its top. New shared state goes on `Services`, never a per-handler relay struct.

```rust
pub async fn run_my_handler<T, L>(
    services: Arc<Services>,
    client: Arc<TwitchIRCClient<T, L>>,
    broadcast_tx: broadcast::Sender<Inbound>,
) where T: Transport, L: LoginCredentials {
    /* subscribe, filter, then act inside inbound.handler_span("my_handler") */
}
// spawn.rs: spawn it, add the JoinHandle to HandlerSet, add an exit arm to await_shutdown's select!
```

New chat command: implement `Command` and register it in `commands.rs`.

## Adding an AI tool

Every tool of Aurora and Grok except the Memory tools implements `AiTool` (`crates/core/src/ai/toolbox.rs`), holds its own clients and states its own rules. `ai/turn.rs` needs no edit.

1. A module `crates/core/src/ai/<name>_tool.rs` with the tool: a `pub(crate)` struct, so clippy reports one that is never added.
2. A `mod` line in `crates/core/src/ai/mod.rs`.
3. A `toolbox.add(...)` in `crates/core/src/twitch/handlers/ai_tools.rs`, only when its backend is configured. The order there is the request order.
4. Its name in the expected list of `every_tool_is_offered_in_a_fixed_order_per_agent` (`crates/core/tests/ai/grok.rs`).

Only when needed: a prompt section in `preset.ron`, opened with `{% if "<tool>" in tools %}` (`docs/ai-prompts.md`), and `AiTool::enabled` for a live on/off setting.

The compiler makes you write every field of `ToolRules`, but only a review catches a wrong value:

- `audience`: `Both` also gives the tool to Grok.
- `needs_viewer`: `false` on a tool that acts as the viewer or on something of theirs lets a Proactive Turn act for someone who never asked (ADR-0022).
- `limit`: `Limit::None` on a paid or rate-limited service lets one Turn use it up.
- `on_shutdown`: `Drop` cuts a running call, so never use it on a tool that writes.
- `public`: `None` hides the tool from `/commands`; a Viewer-Facing Tool needs its public text here.

## Testing

- Add a test only for a bug fix (reproduce first) or an edge case no existing test covers. It must fail on a plausible user-visible regression; never pin defaults, wording, HTML substrings, serde/derive output, or wiring. Extend an existing table-driven test before writing a new fn.
- Bot integration: `TestBotBuilder` in `crates/core/tests/common/test_bot.rs`. Core itests are grouped into `[[test]]` targets (`ai`, `aviation`, `tracker`, `irc`; `autotests = false`): add a file under `crates/core/tests/<group>/` and `mod` it from that group's `main.rs`.
- External HTTP: `wiremock`.
- Web: route tests in `crates/web/tests/{auth,routes}/`, helpers in `tests/helpers/mod.rs`.
- E2e: `just e2e` (runs only the `e2e` binary: `cargo nextest run -p twitch-1337-web --features e2e -E 'binary(e2e)'`).

## Issues and triage

GitHub Issues via `gh`. An issue's category is its GitHub issue type (`gh issue edit <n> --type …`), not a `type:` label; `type:` labels are for PRs. External PRs are not a triage surface. Triage roles are the `status:` labels. See `docs/agents/issue-tracker.md`, `docs/agents/triage-labels.md`, and `docs/agents/domain.md` (one `CONTEXT.md` + `docs/adr/`).

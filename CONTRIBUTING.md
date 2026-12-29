# Contributing

Thanks for contributing to twitch-1337. This file covers repo conventions that aren't obvious from the code. For build/test commands and code rules see [AGENTS.md](AGENTS.md).

For user-facing text, follow the [writing guide](docs/writing.md) and the existing
[domain terminology](CONTEXT.md). The guide covers German utility replies and public help,
English dashboard text, and the boundary between interface wording and agent voices.

## Pull requests

PRs are welcome, from forks or otherwise. For larger changes, opening an issue first to agree on the approach saves rework. Bug reports and feature requests go in issues; a PR description is not a substitute for one.

1. Fork (or branch from `main`), commit, push.
2. Open a PR against `main` with a Conventional Commit title (squash merge uses it as the commit subject), a **Summary**, and a **Test plan**. Keep the template's **After merge** section when the change needs a manual step or changes config, settings or state files.
3. Workflow runs on PRs from outside contributors wait for maintainer approval before they start. Fork runs get a read-only token and no repository secrets.
4. A PR can merge once the required status checks pass (see § CI and releases) and it has no conflicts, even if `main` has moved on. Rebase only to resolve a conflict or when the PR needs something from the newer `main`.
5. The maintainer merges with squash, then checks that the `CI` push run on `main` passes: two green PRs can still break it together, and that run is the only full test of the combined code. A red `main` is fixed or reverted before anything else merges, and it [cannot be released](#releases).

`main` is protected by a repository ruleset that applies to everyone, including admins: no direct pushes, no force-push or deletion, linear history, squash-only merges, and all review conversations resolved before merge. No approving review is required.

## Labels

Issues are classified by a GitHub **issue type**, PRs by a `type:` label. Both carry `system:` labels when applicable; `topic:`, `deps:`, and `status:` stack on top as needed.

### Issue types — what kind of issue

| Type | Use when |
|---|---|
| Bug | Functional defect — something is broken |
| Feature | New feature or capability |
| Security | Security vulnerability or hardening (supersedes Bug) |
| Task | Refactor, docs, debt, or any other work; add `topic:refactor`, `topic:docs`, or `topic:debt` to say which |

Pick exactly one type per issue (`gh issue edit <n> --type Bug`). Issues carry no `type:` label.

### `type:` — what kind of change (PRs only)

| Label | Use when |
|---|---|
| `type:bug` | Functional defect — something is broken |
| `type:feat` | New feature or capability |
| `type:refactor` | Structural refactor or code-quality cleanup (no user-visible change) |
| `type:security` | Security vulnerability or hardening (supersedes `type:bug`) |
| `type:docs` | Docs-only change |
| `type:ci` | CI, workflows, build, release or Docker tooling (no bot behaviour change) |
| `type:debt` | Accumulated technical debt — cleanup, coverage gaps, sunset |

Pick exactly one `type:` per PR. `type:security` takes precedence over `type:bug` when both apply.

### `system:` — which subsystem

| Label | Scope |
|---|---|
| `system:ai` | LLM, `!ai` command, memory, prefill |
| `system:aviation` | ADS-B, flight tracker, `!fl`/`!track` |
| `system:ping` | Ping subsystem — `!p`, ping templates, render/validate |
| `system:tracker` | 1337 tracker + leaderboard + hall of shame (`!1337`) |
| `system:schedule` | Scheduled messages + hot-reload |
| `system:irc` | IRC client core, broadcast channel, latency monitor |
| `system:config` | `config.toml` schema, loader, file watcher |

Stack multiple when a change crosses subsystems.

### `topic:` — cross-cutting concern

| Label | Use when |
|---|---|
| `topic:concurrency` | Race conditions, locking, async correctness |
| `topic:reliability` | Error handling, fallbacks, timeouts, retries |
| `topic:perf` | Performance, latency, throughput |
| `topic:no-deploy` | CI/workflow-only; merge does not rebuild or redeploy the bot |
| `topic:refactor` | Issue (type Task): structural refactor or code-quality cleanup |
| `topic:docs` | Issue (type Task): docs-only change |
| `topic:debt` | Issue (type Task): accumulated technical debt — cleanup, coverage gaps, sunset |

### `deps:` — Dependabot buckets

| Label | Ecosystem |
|---|---|
| `deps:rust` | Cargo dependency update |
| `deps:actions` | GitHub Actions update |
| `deps:docker` | Docker base image or Cloudflared update |

Applied automatically by Dependabot per `.github/dependabot.yml`.

**Dependabot merge guidance:** `deps:actions` PRs (labeled `topic:no-deploy`) update CI workflows only — merge them in batches when convenient; path filters prevent a Docker rebuild or homelab redeploy. Rust and Docker base image updates trigger a rolling release. Cloudflared updates change Compose independently of the bot image; check the [Compose prerequisites](#compose-runtime) before merging.

### `status:` — triage state

| Label | Meaning |
|---|---|
| `status:needs-triage` | Maintainer needs to evaluate this issue |
| `status:needs-info` | Waiting on the reporter for more information |
| `status:ready-for-agent` | Fully specified, ready for an AFK agent |
| `status:ready-for-human` | Requires human implementation |
| `status:wontfix` | Intentionally not pursuing |
| `status:duplicate` | Duplicate of another issue or PR |

Contributors don't need to set labels; the maintainer applies them during triage.

## Commit messages

Conventional Commits. Scope is optional but helpful — prefer the subsystem (`ping`, `schedule`, `aviation`, `ai`, `config`, `ci`, etc.).

```
feat(ping): add !p pause command
fix(schedule): reconcile hot-reload on content changes
refactor: split main.rs into handler modules
```

Body explains the *why* when it isn't obvious from the diff.

### AI agents (Cursor, Claude Code, etc.)

Agents should follow [AGENTS.md § Agent workflow](AGENTS.md#agent-workflow): keep the conventional `type(scope):` prefix, but write the **subject** in unhinged gen-z slang. The **body** stays normal, professional prose — stupid subject, serious explanation. Example:

```
fix(chat): bestie the websocket literally ate shit and died 💀

The handler assumed every inbound message included a user ID. Anonymous
viewer messages omitted the field and caused a panic. Guard the optional
field and skip processing when absent.

Assisted-by: <tool> (<model>)
```

Human contributors can use plain subjects; the gen-z bit is for agents only.

## GitHub Actions dependencies

Reference actions by a specific version tag, without an inline commit SHA or
version comment. `.github/workflows/actions.lock` records the exact commits,
transitive dependencies, and source-repository identities for every workflow.

After adding a workflow or changing any `uses:` reference or action definition,
regenerate and verify the lockfile from the repository root:

```bash
gh extension install github/gh-actions-lock --pin v0.5.1
gh actions-lock
gh actions-lock --verify
```

Never edit `actions.lock` by hand. Include its regenerated changes in the same
PR as the workflow changes. Review changed commits as dependency code changes;
investigate any changed `owner_id` or `repo_id`, because that means the
source-repository identity changed. Dependabot updates both action tags and
their matching lockfile entries.

Pull requests changing workflows, the lockfile, or an `action.yml` /
`action.yaml` run the read-only `actions lockfile` verification check. It does
not commit updates automatically.

## Before committing

Run the CI gate locally before pushing (CI rejects anything that fails):

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace   # `cargo test --workspace` if nextest is missing
```

`cargo deny check` runs in CI; run it locally when you touch dependencies.

## CI and releases

Branch prefixes: `feature/`, `spec/`, `fix/`, `refactor/`, `build/` (CI, dependencies, Docker), `docs/` (docs-only); kebab-case slug.

### Required status checks

| Check | Workflow | Purpose |
|---|---|---|
| `fmt` | ci.yml | `cargo fmt --check` |
| `clippy` | ci.yml | `cargo clippy --workspace --all-targets -- -D warnings` (incl. the denied `unused_dependencies` cargo lint), then `cargo check -p twitch-1337` (production features, without test-only APIs), `cargo doc` (broken intra-doc links) and `cargo machete` (unused deps incl. dev-deps) |
| `test` | ci.yml | Unit tests of the library crates (`cargo nextest run --workspace --lib`) |
| `integration tests` | ci.yml | All other tests except e2e: `tests/` targets and the binary's unit tests |
| `e2e` | ci.yml | web crate WebDriver tests (`--features e2e`) |
| `cargo deny` | ci.yml | `deny.toml`: banned crates (ring), license allow list, allowed sources, RustSec advisories. PRs check advisories only when `Cargo.lock` or `deny.toml` changes; code pushes to `main` and a weekly run always do |
| `container checks` | docker-pr.yml | Compose validation and offline AMD64 image smoke tests on relevant PRs |
| `hadolint (Dockerfile)` | sast.yml | Dockerfile lint, SARIF → Security tab |
| `trivy config (IaC)` | sast.yml | IaC misconfig scan, HIGH/CRITICAL only |
| `actionlint (workflows)` | sast.yml | Workflow YAML + shell lint |
| `zizmor (workflows)` | sast.yml | Workflow security (injection, perms, pinning) |
| `gitleaks (secrets)` | sast.yml | Full-history secret scan; false positives by fingerprint in `.gitleaksignore` |
| `actions lockfile` | verify-lockfile.yml | Verify action pins, workflow coverage, and source identities |

The `ci` nextest profile (`.config/nextest.toml`) sets `fail-fast = false`, kills a test after 2 minutes and retries only the web e2e binary (2×, 1 s); flaky passes stay marked flaky in JUnit.

**Container checks** always reports a result. Compose-only changes validate the stack without building Rust. Manifests, build scripts, baked flight, location and tarot data, Docker inputs and changes to the check itself exercise the production Dockerfile without publishing or writing the production cache. Other PRs skip both steps, including those that only change Rust source, web templates, web assets or prompts: the release build after the merge smoke-tests the image before it deploys.

**Action pins:** every workflow must be listed in `.github/workflows/actions.lock`, or GitHub refuses to run it. Run `gh actions-lock` after adding a workflow or changing an action. Trivy stays locked at v0.36.0 because of the March 2026 supply-chain incident. Tool installers take the tool as an input (`taiki-e/install-action@vX.Y.Z` + `with: tool: nextest`).

### Scheduled and non-required workflows

- `coverage` in `ci.yml` runs `cargo llvm-cov nextest --workspace` on pushes to `main` that change code or `ci.yml` (summary and lcov artifact, no threshold). PRs do not measure coverage.
- `Docker` also runs on the 1st of each month, 02:00 UTC, as a clean build that refreshes the base image, system packages and CA certificates. It deploys like any other release unless a manual deployment is being held.
- `Docker image scan`, Sundays 05:00 UTC: rescans `:latest` for fixable HIGH/CRITICAL findings and fails if there are any.
- `CodeQL`, Sundays 06:00 UTC: scans Rust, JavaScript, Python and the workflows; findings go to the Security tab. Keep CodeQL default setup off, or GitHub rejects the uploads.
- `GHCR retention`, Sundays 04:00 UTC: deletes expired images while the repository variable `GHCR_RETENTION_ENABLED` is `true`. It keeps the newest 30 verified releases **and** all releases from the past 30 days with their child manifests, plus `:latest`, the current and previous working releases, and running or recent candidates. Incomplete registry or deployment data stops it before it deletes anything. A manual run only previews.
- `Data refresh`, Sundays 03:00 UTC: the `twitch-1337-data-refresh` GitHub App opens a `chore/data-refresh` PR with fresh location/OurAirports CSVs; title and body count rows added, removed and changed per file (`just data-refresh` locally prints the same summary).

The repo is public. Secret scanning, push protection, private vulnerability reporting (`SECURITY.md`), and Dependabot alerts + security updates are on.

### Releases

Merging a change to the image or `compose.yaml` deploys it. The reasoning is in [ADR-0023](docs/adr/0023-immutable-container-releases.md).

1. `Docker` builds the static binary once and pushes it as `candidate-<run_id>-<attempt>`.
2. The candidate must pass signature, vulnerability scan, provenance, SBOM and smoke checks, and `CI` must have passed on `main` for the same commit. Then the same digest gets its permanent tag, `b<run>.<attempt>`. A failure here leaves production alone.
3. The run records a `production` deployment, moves `:latest` to that digest and calls Dockhand.
4. `/healthz` must report the new build and full commit within 60 seconds. Only then does the release count as working.

The `ci` job in `docker.yml` checks the `CI` run of the push itself; PR and weekly runs do not count, and neither does coverage. If the push changed neither code nor `ci.yml`, CI skipped its jobs, so the result of the parent commit counts. A change to `ci.yml` alone runs every job but builds no image. The job waits up to 40 minutes for CI to finish and 10 minutes for a missing run to appear, then blocks the release. Rehearsals and the monthly build need passing CI too. `Manual deployment` never checks CI.

A Compose-only change skips the build and the CI check, and redeploys the running image. If several changes land during a build, only the newest is deployed, with everything before it. Anything a failed run missed goes out with the next release.

To check a build without deploying it, run **Docker** on `main` with the rehearse option checked (the default). Uncheck it to release the current `main`. The other option ignores the build cache.

The dashboard sidebar, `!v`, `/healthz` and the `Build info` startup log show what is running. There are no version tags, GitHub Releases, or changelog; `git log` on `main` is the release history. The workspace version stays `0.0.0`.

### Rollback and manual deployment

Run **Manual deployment** on `main`. It never builds. Start a new run each time; reruns are refused.

| Operation | Effect |
|---|---|
| `redeploy` | Deploys the current `:latest` again, for example after a Dockhand failure |
| `rollback` | Deploys the most recent working release other than `:latest` |
| `deploy-build` | Deploys the given `b<run>.<attempt>`. A release that never ran successfully is scanned and verified again first |

`rollback` and `deploy-build` ask you to acknowledge the Compose configuration, because Dockhand does not report which revision it applied. Open the comparison linked in the run first. Dockhand always uses `compose.yaml` from `main`, so revert infrastructure changes with a PR. A rollback never touches the data directory.

After either one, Compose changes and the monthly build keep the version you chose. The next image change on `main`, or a **Docker** run with the rehearse option unchecked, resumes normal releases.

### When a release fails

- **A check failed:** production is unchanged. Fix the cause and merge, or use **Re-run failed jobs** if it was a temporary fault. That reuses the image already built.
- **`ci` blocked the release:** the run summary links the CI run. If CI failed for a temporary reason or was cancelled, re-run it there, wait until it passes, then use **Re-run failed jobs** on the `Docker` run. The weekly `GHCR retention` run deletes the image of a blocked release once it is a day old; **Re-run failed jobs** then fails in `release`, so run **Docker** on `main` with the rehearse option unchecked to build and release the current `main`. Otherwise merge a fix; that release includes the blocked commit. GitHub allows re-runs for 30 days. If a failed CI run is older than that, or the run was deleted, merge a new image change to get a fresh result.
- **The rollout failed or could not be confirmed:** `:latest` may already point at the new release. Check Dockhand and `/healthz`, then use `redeploy` or `rollback`. Compose-only changes stay blocked until a release is confirmed; new image releases are not.
- **The bot refuses to start over a state file:** the startup log names the damaged file or the invalid entries. The file is untouched, so `rollback` works if the release caused it. Otherwise repair the file in the data directory. Files named `*.quarantine-<time>` were set aside while the bot kept running, and can be deleted once you no longer need them ([ADR-0024](docs/adr/0024-damaged-state-files.md)).
- **Dockhand's response was lost:** the run does not call it again. It can only confirm the release by itself when the image changed and `compose.yaml` did not.
- **The runner died and the deployment is stuck in progress:** find out what is running before you give that deployment a final status through the Deployments API.

Never rerun a **Docker** run that lists a job named `deploy`: it uses the old workflow, which published without checks. Never delete the `bootstrap` deployment, because releases and image cleanup both need that record.

### Production settings

| Where | Setting |
|---|---|
| GitHub secrets | `DOCKHAND_WEBHOOK_URL`, `DOCKHAND_WEBHOOK_SECRET` |
| GitHub variables | `HEALTH_URL` (public `/healthz`), `GHCR_RETENTION_ENABLED` |
| GitHub environment | `production`, limited to `main`, no approval rule |
| Dockhand stack | Tracks `main`, webhook on, **Force redeployment** on, Git polling off, `CLOUDFLARE_TUNNEL_TOKEN` as a secret |
| Host | External `shared` network for SearXNG and OTel; `./data` owned by `65532:65532` |

A workflow that calls `docker-deploy.yml` must pass both secrets by name. GitHub leaves a missing one empty without an error. Any job that writes to GHCR needs the `ghcr-artifacts` concurrency group, so it cannot overlap with image cleanup.

The dashboard must be enabled in production, because `/healthz` confirms each release. Point uptime monitors for the IRC connection at `/readyz`.

For a new host, create the data directory before the first deployment (`sudo install -d -m 0700 -o 65532 -g 65532 ./data`) and add a `config.toml` that user can read. Compose refuses to start without the directory. The bot's root filesystem is read-only; only `/data` is writable.

Compose copies the tunnel token into the `tunnel` container when it is created, so recreate that container after changing the token. Both services write to Docker's `local` log driver (five 10 MB files each); read them with `docker compose logs` or `just logs`.

### SSH operations

Rename an existing `.deploy.env` to `.ops.env` in the checkout root. Both names are gitignored; only `.ops.env` is loaded. Local development needs neither setting.

- `just logs` follows Compose logs over SSH using `DEPLOY_HOST` (SSH destination).
- `just mount-prod-data` mounts `PROD_DATA_REMOTE` (`user@host:/path`) read-only at `./prod-data` via SSHFS. Run `just unmount-prod-data` when finished.

### Dependabot

Weekly PRs for `cargo`, `rust-toolchain`, `github-actions`, `docker` and `docker-compose` (`.github/dependabot.yml`). Cargo minor+patch are grouped as `rust-minor-patch`, Actions minor+patch as `actions-minor-patch`; Docker bumps update both tag and sha256 digest. Compose checks Cloudflared separately with a seven-day cooldown and ignores the rolling bot `:latest`. A cargo bump that breaks `clippy` or `test` is fixed on the dependabot branch and force-pushed (`git push origin dependabot/cargo/<name>-<ver>`).

### When `cargo deny` fails

- Check open Dependabot PRs first; a bump may be queued.
- Transitive vuln: `cargo tree -i <crate>` to find the parent and bump it. Two majors of one crate in `Cargo.lock` must both be resolved.
- Last resort: add the id to `[advisories] ignore` in `deny.toml` with a `reason`.
- New git dependency: add its repo to `[sources] allow-git`.
- Rejected license: add the SPDX id to `[licenses] allow` only if permissive (or MPL-style file-level copyleft); otherwise drop the dependency.

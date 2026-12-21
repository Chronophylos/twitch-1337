# Contributing

Thanks for contributing to twitch-1337. This file covers repo conventions that aren't obvious from the code. For build/test commands and code rules see [AGENTS.md](AGENTS.md).

For user-facing text, follow the [writing guide](docs/writing.md) and the existing
[domain terminology](CONTEXT.md). The guide covers German utility replies and public help,
English dashboard text, and the boundary between interface wording and agent voices.

## Pull requests

PRs are welcome, from forks or otherwise. For larger changes, opening an issue first to agree on the approach saves rework. Bug reports and feature requests go in issues; a PR description is not a substitute for one.

1. Fork (or branch from `main`), commit, push.
2. Open a PR against `main` with a Conventional Commit title (squash merge uses it as the commit subject), a **Summary**, and a **Test plan**.
3. Workflow runs on PRs from outside contributors wait for maintainer approval before they start. Fork runs get a read-only token and no repository secrets.
4. All required status checks must pass (see § CI and releases). The `strict` policy means the branch must be up to date with `main`; rebase or use **Update branch** when it falls behind.
5. The maintainer merges with squash.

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
| `system:aviation` | ADS-B, flight tracker, `!up`/`!fl`/`!track` |
| `system:ping` | Ping subsystem — `!p`, ping templates, render/validate |
| `system:tracker` | 1337 tracker + leaderboard (`!lb`) + hall of shame (`!sb`, `!pw`) |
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
| `clippy` | ci.yml | `cargo clippy --workspace --all-targets -- -D warnings` (incl. the denied `unused_dependencies` cargo lint), then `cargo doc` (broken intra-doc links) and `cargo machete` (unused deps incl. dev-deps) |
| `test` | ci.yml | `cargo llvm-cov nextest --workspace` (lcov artifact, no threshold) |
| `e2e` | ci.yml | web crate WebDriver tests (`--features e2e`) |
| `cargo deny` | ci.yml | `deny.toml`: RustSec advisories, banned crates (ring), license allow list, allowed sources; also weekly |
| `container checks` | docker-pr.yml | Compose validation and offline AMD64 image smoke tests on relevant PRs |
| `hadolint (Dockerfile)` | sast.yml | Dockerfile lint, SARIF → Security tab |
| `trivy config (IaC)` | sast.yml | IaC misconfig scan, HIGH/CRITICAL only |
| `actionlint (workflows)` | sast.yml | Workflow YAML + shell lint |
| `zizmor (workflows)` | sast.yml | Workflow security (injection, perms, pinning) |
| `gitleaks (secrets)` | sast.yml | Full-history secret scan; false positives by fingerprint in `.gitleaksignore` |
| `actions lockfile` | verify-lockfile.yml | Verify action pins, workflow coverage, and source identities |

The `ci` nextest profile (`.config/nextest.toml`) sets `fail-fast = false` and retries only the web e2e binary (2×, 1 s); flaky passes stay marked flaky in JUnit.

**Container check rollout:** after the first green `container checks` run, require that exact job name in the `main` ruleset. The job always reports a result. Compose-only changes validate the stack without building Rust. Image inputs and changes to the check itself exercise the production Dockerfile without publishing or writing the production cache. Unrelated PRs skip both steps.

**Lockfile rollout handoff:** after the first green `actions lockfile` run, add that check to the `main` ruleset's required checks and enable **Require lockfile** for all targeted workflows, keeping **Require actions to be pinned to a full-length commit SHA** enabled. Trivy stays locked at v0.36.0 because of the March 2026 supply-chain incident. Tool installers take the tool as an input (`taiki-e/install-action@vX.Y.Z` + `with: tool: nextest`).

### Scheduled and non-required workflows

- `Docker` keeps the legacy publisher for image-changing pushes. Manual runs default to candidate rehearsal. `Docker image scan` scans the exact digest independently of Dockhand, and `:latest` Sundays 05:00 UTC (fixable HIGH/CRITICAL). A failed scan blocks candidate release but cannot undo legacy publication.
- `GHCR retention`, Sundays 04:00 UTC: retain the newest 30 verified releases **and** all releases from the past 30 days, including their child manifests. Keep active candidates and allow at least 24 hours for abandoned ones. Candidate aliases sharing a release digest expire with that version, never by deleting the shared version.
- `Data refresh`, Sundays 03:00 UTC: the `twitch-1337-data-refresh` GitHub App opens a `chore/data-refresh` PR with fresh location/OurAirports CSVs; title and body count rows added, removed and changed per file (`just data-refresh` locally prints the same summary).

The repo is public. Secret scanning, push protection, private vulnerability reporting (`SECURITY.md`), and Dependabot alerts + security updates are on.

### Release (rolling)

1. Merge to `main`; `docker.yml` builds the musl static binary and pushes `:latest` + `:b<N>`.
2. The homelab webhook fires on the GHCR push; the server pulls `:latest` and `docker compose up -d`.
3. The dashboard sidebar and the `Build info` startup log show `BUILD_NUM` + `GIT_SHA`: the source of truth for what runs.
4. Until cutover, identify the previous working digest from deployment records, not by subtracting one from a workflow number.

There are no version tags, GitHub Releases, or changelog; `git log` on `main` is the release history. The workspace version stays `0.0.0`. Production images are built and deployed only through GitHub Actions. Verify a static build with `ldd target/x86_64-unknown-linux-musl/release/twitch-1337` → "statically linked".

### Compose runtime

**Before merging:** Dockhand fetches current `main` on every webhook. Do not rely on a delayed rollout.

1. Record the installed Dockhand and Docker Compose versions. Deploy a disposable Git stack through the same webhook mechanism with a harmless, nonempty environment-backed secret. Confirm the tunnel user can read `/run/secrets/tunnel_token` (UID:GID `65532:65532`, mode `0400`) and only `TUNNEL_TOKEN_FILE`, not the token, appears in the container environment. `docker compose config --quiet` alone does not test secret delivery.
2. Check the pinned Cloudflared image still runs as that user and accepts `tunnel run --token-file`. Verify a connection with a disposable tunnel. Set `CLOUDFLARE_TUNNEL_TOKEN` as a Dockhand stack secret, not a host file. Compose copies it into the tunnel's writable container layer at creation; recreate `tunnel` after rotation.
3. Verify the external `shared` network exists for SearXNG and OTel. Only the bot joins it. Both services start independently on the default network; neither publishes host ports.
4. Check that `./data` resolves to the existing production data directory in Dockhand's checkout and is readable and writable by `65532:65532`. For a **new** stack, create it first (`sudo install -d -m 0700 -o 65532 -g 65532 ./data`) and provision `config.toml` for that user. Compose refuses a missing directory. With disposable data, check that the bot persists changes across recreation, cannot write outside `/data` on its read-only root, and exits cleanly on SIGTERM within 30 seconds.

Both services use `unless-stopped` and Docker's `local` log driver (five 10 MB files per container, rotated files compressed). Use `docker compose logs` or `just logs`. Until deployment confirmation moves to Actions, check Dockhand's rollout result, the running image versions and public dashboard after each deployment.

### Candidate rehearsal (before production cutover)

Run **Docker** on `main` with **Rehearse verification** checked. A clean build bypasses cache reads and refreshes the base and system packages; the monthly rehearsal always does this. Clearing rehearsal explicitly requests the old live publisher. Never use it for testing.

Check the summary for `candidate-<run_id>-<attempt>`'s digest, the executable inventory, SPDX Rust packages, max provenance, signature, scan and smoke results. Only passing candidates receive `b<run>.<attempt>`. A rerun of failed jobs reuses the original build outputs. Check that the release tag resolves to the signed index and `latest` did not move. No candidate calls Dockhand. See [ADR-0023](docs/adr/0023-immutable-container-releases.md).

Run **GHCR retention** manually for a read-only preview. Keep `GHCR_RETENTION_ENABLED` unset until the production bootstrap is recorded, the legacy publisher has been replaced, and the preview has been checked against known-good digests. Production deployment payloads must include `kind` and `digest`; register exactly one successful `bootstrap`. All future package writers must share the `ghcr-artifacts` serialization group with cleanup. Only then set the repository variable to `true` for scheduled deletion. Manual runs remain read-only.

### Verified deployment cutover (operator only)

Leave `VERIFIED_DEPLOYMENTS` unset until [#912](https://github.com/Chronophylos/twitch-1337/issues/912). Require a rehearsal on `main` with **all** gates green, including the immutable release tag. Check the Compose prerequisites, force redeployment and the uncached public `/healthz` URL. Configure the `production` environment (no approval rule), the variable `HEALTH_URL`, and the secrets `DOCKHAND_WEBHOOK_URL` and `DOCKHAND_WEBHOOK_SECRET`. Existing repository-level secrets are enough; an environment secret of the same name wins. Callers of `docker-deploy.yml` must forward both secrets by name, or they arrive empty. The rollout stops before promotion if any of the three is missing. The job uses environment settings without generating a second deployment record.

Drain the old publisher and pause merges and dispatches. After a fresh scan, match the actual running build and full revision to the `latest` digest. Record one successful `production` deployment using the Deployments API, with payload `kind: bootstrap`, `run: 0`, `held: false`, `digest`, `build`, `revision`, `source` and `baseline` (processed main commit), `compose` (expected blob SHA) and `confirmed_compose` (actual blob SHA, or null). Stop on disagreement. Set the repository variable `VERIFIED_DEPLOYMENTS=true`, then dispatch **Docker** on `main` with rehearsal unchecked. Check the signed digest, `latest`, Dockhand, health identity and deployment status. Never rerun an old publisher after cutover. Drain all writers before disabling this switch; disabling restores legacy publication.

**Manual deployment** on `main` never builds. Use a new dispatch, not a workflow rerun. `redeploy` retries the promoted digest. `rollback` selects the most recent distinct working digest (the last working one if promotion failed). `deploy-build` accepts only a verified `b<run>.<attempt>` tag and repeats blocking checks if it never succeeded. Recovery scans are advisory. Inspect the Compose comparison before acknowledging changed or unknown configuration. Dockhand pulls current `main`; revert infrastructure through Git, never by restoring application data. A rollback holds across scheduled refreshes and stack-only edits until new application inputs or explicit release dispatch.

On a lost webhook response, only a distinct application-only identity can confirm rollout. Otherwise inspect the stack and retry explicitly; do not automatically resend. An unconfirmed rollout blocks automatic Compose-only changes, not new releases. If a request is left in progress after runner failure, reconcile against Dockhand and the running identity before recording a terminal deployment status.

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

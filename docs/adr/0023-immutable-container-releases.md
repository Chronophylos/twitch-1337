---
status: accepted
date: 2026-12-21
summary: Verify one image digest, promote it without rebuilding, and confirm production separately
relates: [ADR-0009, ADR-0015, "#903"]
---

# ADR-0023: Immutable container releases and verified production deployments

## Context

One bot serves one channel. Each restart interrupts IRC and discards in-memory
state. Publishing `latest` before checking the image lets production pull a
broken build. Conversely, a successful push says nothing about which build is
running. A workflow rerun can produce different bytes from the same commit.

Dockhand pulls Compose from `main` on each webhook. The image and the stack
configuration can change independently, and the bot writes persistent state
that an older executable may no longer understand.

## Considered options

1. Publish every merge directly to `latest` and check it afterwards. This is
   simple but makes production the first place a packaging failure is visible.
2. Rebuild a tested commit for deployment or recovery. This repeats expensive
   work and cannot guarantee the same artifact.
3. Verify a Candidate by digest, then select that digest for production and
   confirm the Deployment separately. This requires durable deployment history.

## Decision

Choose option 3. GHCR stores artifacts. GitHub Deployments records production
requests, their order, the intended digest and configuration, and the outcome.
A later inactive status does not erase an earlier successful Deployment.

### Verify once, promote by digest

Build once per attempt. Smoke-test the packaged image, scan it for fixable
high or critical findings and verify signed provenance against the digest,
repository, workflow and source revision. Missing evidence or a failed check
blocks release. Give each Verified Release an immutable `b<run>.<attempt>`
tag, even if superseded. Promotion moves only `latest` to that same digest.
It does not make the release known-good.

CI must also have passed on `main` for the released commit before it gets that
tag. Two PRs can each pass alone and break together, so their own checks are not
enough. The build does not wait for CI. A missing or unfinished CI run blocks the
release. Recovery and Compose-only updates select an existing release and never
depend on CI.

### Order production changes

Serialize promotion and deployment together. Finish active work, but coalesce
pending automatic changes and check for supersession just before promotion.
A docs-only push must not displace a pending release. Carry forward unprocessed
image and Compose changes: a Compose edit following a pending code change must
deploy both, not just the configuration.

Record a manual rollback request before it waits for an active Deployment.
Older pending work cannot overwrite it. Track the application source already
processed separately from the revision running in production. After rollback,
a Compose edit keeps the selected image and a scheduled rebuild can verify but
not promote. A new application change or explicit release request resumes
promotion without a separate freeze switch.

### Confirm the rollout

Require Dockhand to report success without skipping, then check the public
`/healthz` for the expected build and full revision. It measures liveness;
`/readyz` reports IRC readiness separately. A Twitch outage alone must not
fail a rollout. Internal faults still terminate the bot (ADR-0015).

An explicit failure stands. If the response is lost, do not repeat the webhook:
only a **different**, matching application identity can confirm an application-only
change. An unchanged build cannot prove a redeploy, and no health response
proves a Compose change. Record the intended Compose blob separately from any
confirmed applied revision. Dockhand can fetch a newer `main` after the final
supersession check and its webhook does not attest to the applied blob.

An unconfirmed Deployment never advances known-good history. Allow new
application releases and manual retries, but block automatic Compose-only
updates: pulling `latest` could silently retry the failed release.

### Recover without rebuilding

Operators can retry the promoted digest or restore the previous distinct
Known-Good Release. Rescan recovered releases asynchronously so scanner
availability cannot prevent recovery. Explicitly selecting a build with no
successful production history requires fresh smoke, scan and attestation
checks, regardless of which earlier checks passed. Never select a Candidate.

Protect the deployed, promoted and previous known-good digests, active
Candidates and all referenced manifests and attestations during retention.
If history is incomplete, do not guess what is safe to delete. At cutover,
confirm and scan the running digest and record it as the sole legacy recovery
exception, not a signed release. Retire the exception after two distinct fully
verified releases have deployed successfully (ADR-0009).

## Consequences

- A release can be verified without ever running, and `latest` can point to a
  failed Deployment. Recovery uses confirmed history, not tag arithmetic.
- A managed Deployment requires the public dashboard even though standalone
  operation does not. A successful rollout confirms reachability, not IRC health.
- Image rollback neither restores Compose nor reverses data migrations. Surface
  configuration differences or missing evidence, require acknowledgement of
  mismatches, and revert configuration through Git when needed. Never roll back
  the image or persistent data automatically.

## Amendments

- 2026-12-29 (#1067): a release also needs passing CI on `main` for its commit

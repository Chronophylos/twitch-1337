# Justfile for twitch-1337

# Deploy recipes read DEPLOY_HOST (ssh destination) and PROD_DATA_REMOTE
# (sshfs source, `user@host:/path`) from the gitignored `.deploy.env`.
set dotenv-filename := ".deploy.env"
set dotenv-load

# The main checkout's dev-data, so `just dev` and the `dev-web` of every
# worktree share one data dir (writes are tmp + rename, last writer wins).
# Override on the command line: `just dev_data=/path dev-web`. An exported
# DATA_DIR is deliberately ignored: shells set it for other runs.
dev_data := parent_directory(`git rev-parse --path-format=absolute --git-common-dir`) / "dev-data"

# Default recipe - show available commands
default:
  @just --list

# Build the Docker image. Passes the current commit SHA so the running
# binary can report it via `!v` and the sidebar brand-meta.
build:
  podman build \
    --build-arg GIT_SHA=$(git rev-parse --short=12 HEAD) \
    --build-arg CREATED=$(date -u +%Y-%m-%dT%H:%M:%SZ) \
    -t chronophylos/twitch-1337:latest .

# Build with no cache (force full rebuild)
build-no-cache:
  podman build --no-cache \
    --build-arg GIT_SHA=$(git rev-parse --short=12 HEAD) \
    --build-arg CREATED=$(date -u +%Y-%m-%dT%H:%M:%SZ) \
    -t chronophylos/twitch-1337:latest .

# Push the image to docker host
push:
  podman save localhost/chronophylos/twitch-1337:latest | ssh "${DEPLOY_HOST:?set DEPLOY_HOST in .deploy.env}" 'docker load'

# Restart container on docker host
restart:
  ssh "${DEPLOY_HOST:?set DEPLOY_HOST in .deploy.env}" 'docker compose --ansi always --project-directory twitch up -d'

# Tail logs on docker host
logs:
  ssh "${DEPLOY_HOST:?set DEPLOY_HOST in .deploy.env}" 'docker compose --ansi always --project-directory twitch logs -f'

# Deploy image and restart pod
deploy: build push restart

# Mount prod data dir from docker host via sshfs at ./prod-data
mount-prod-data:
  mkdir -p prod-data
  sshfs "${PROD_DATA_REMOTE:?set PROD_DATA_REMOTE in .deploy.env}" prod-data

# Unmount prod data dir
unmount-prod-data:
  fusermount -u prod-data

# Run bot + dashboard locally with debug logging and OAuth bypass.
# `dev-login` feature mounts /_dev/login on the dashboard — open it once to
# mint a mod session without round-tripping Twitch OAuth. Production builds
# (Dockerfile) compile without the feature, so the route does not exist.
dev:
  DATA_DIR='{{dev_data}}' RUST_LOG=info,twitch_1337=debug,twitch_1337_core=debug,twitch_1337_web=debug cargo run -p twitch-1337 --features dev-login

# Run the dashboard alone (no IRC, no Helix) on a non-conflicting port.
# Lets a worktree iterate on dashboard views in parallel with the full bot
# above, on the same dev-data (see `dev_data`).
# Default bind 127.0.0.1:8761; override positionally: `just dev-web 127.0.0.1:8762`.
dev-web bind="127.0.0.1:8761":
  DATA_DIR='{{dev_data}}' BIND_ADDR={{bind}} RUST_LOG=info,twitch_1337_web=debug cargo run -p twitch-1337-web --bin web-dev --features dev-login

# Rebuild + restart dev-web on Rust/template changes. Requires
# `cargo install cargo-watch`. Browser auto-refreshes via livereload
# when the new server comes up.
dev-web-watch bind="127.0.0.1:8761":
  DATA_DIR='{{dev_data}}' BIND_ADDR={{bind}} RUST_LOG=info,twitch_1337_web=debug \
    cargo watch -w crates/web/src -w crates/web/templates -w crates/core/src \
      -x 'run -p twitch-1337-web --bin web-dev --features dev-login'

# Kill the running web-dev binary (matches the compiled path so it
# doesn't escape to the parent shell or to a cargo invocation elsewhere).
dev-web-stop:
  -pkill -f 'target/debug/web-dev' 2>/dev/null

# ADR-0020: fail if ring appears anywhere in the workspace graph
# (including test/dev deps). aws-lc-rs is the only rustls provider.
check-no-ring:
  #!/usr/bin/env bash
  set -euo pipefail
  # Cargo.lock still lists ring as an inactive optional dep (rustls-webpki, quinn-proto), so check the resolved tree.
  if [ -n "$(cargo tree --workspace --target all -i ring 2>/dev/null || true)" ]; then
    echo "ring must not appear in the dependency graph (ADR-0020)" >&2
    cargo tree --workspace --target all -i ring >&2
    exit 1
  fi
  echo "ok: no ring in workspace graph"

# Regenerate committed public-dataset CSVs (location + flight OurAirports).
# Requires network + `uv` (for the Python update scripts). Same steps as
# `.github/workflows/data-refresh.yml`.
data-refresh:
  bash scripts/generate_airlines_csv.sh
  uv run scripts/update-airports.py
  uv run scripts/update-plz.py
  bash scripts/update-ourairports.sh

# The `test` CI job covers the web crate's other tests. Starts chromedriver on
# :9515 if not already up and stops it on exit; needs a chromedriver that
# matches the installed Chrome.
# Run only the browser e2e tests
e2e:
  #!/usr/bin/env bash
  set -euo pipefail
  if ! curl -sf http://localhost:9515/status >/dev/null 2>&1; then
    echo "starting chromedriver on :9515"
    # Detached output: an inherited stdout would keep `just e2e | …` open.
    chromedriver --port=9515 >/dev/null 2>&1 &
    pid=$!
    trap 'kill "$pid"' EXIT
    for _ in $(seq 1 30); do curl -sf http://localhost:9515/status >/dev/null && break; sleep 0.3; done
    curl -sf http://localhost:9515/status >/dev/null || { echo "chromedriver did not start (is it installed?)"; exit 1; }
  fi
  WEBDRIVER_URL=http://localhost:9515 cargo nextest run -p twitch-1337-web --features e2e -E 'binary(e2e)'

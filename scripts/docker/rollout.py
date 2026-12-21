"""Trigger one synchronous Dockhand deployment and confirm its public /healthz identity."""

import json
import os
import re
import subprocess
import time


def request(url, seconds, *options):
    # Keep curl diagnostics and both response bodies out of the workflow log.
    result = subprocess.run([
        'curl', '-q', '--silent', '--globoff', '--proto', '=http,https',
        '--max-time', str(seconds), '--write-out', '\n%{http_code} %{size_request}',
        *options, '--url', url,
    ], capture_output=True)
    body, _, metadata = result.stdout.rpartition(b'\n')
    status, _, sent = metadata.partition(b' ')
    try:
        data = json.loads(body)
    except (ValueError, RecursionError):
        data = None
    # Only a response lost after sending the request can be reconciled.
    lost = (result.returncode in (18, 28, 52, 56, 92) and sent.isdigit() and int(sent) > 0
            and status in (b'000', b'200'))
    return result.returncode == 0 and status == b'200', lost, data


def trigger(url, secret):
    ok, lost, data = request(url, 120, '--connect-timeout', '10', '--request', 'POST',
                             '--header', f'X-Gitlab-Token: {secret}')
    if isinstance(data, dict):
        if data.get('success') is not True:
            return 'failed'
        if data.get('skipped') is not None and data['skipped'] is not False:
            return 'skipped'
        if ok:
            return 'accepted'
    return 'response lost' if lost else 'failed'


def confirm(url, build, revision):
    deadline = time.monotonic() + 60
    while (remaining := deadline - time.monotonic()) > 0:
        ok, _, data = request(url, min(3, remaining), '--header', 'Cache-Control: no-cache')
        now = time.monotonic()
        if now > deadline:
            break
        if (ok and isinstance(data, dict) and data.get('build') == build
                and data.get('revision') == revision):
            return True
        # Keep a three-second cadence even when a probe takes the full timeout.
        next_probe = min(deadline, deadline - remaining + 3)
        if now < next_probe:
            time.sleep(next_probe - now)
    return False


def main():
    url = os.environ.get('DOCKHAND_WEBHOOK_URL')
    secret = os.environ.get('DOCKHAND_WEBHOOK_SECRET')
    health = os.environ.get('HEALTH_URL')
    build = os.environ.get('BUILD')
    revision = os.environ.get('REVISION', '')
    if not (url and secret and health and build and re.fullmatch('[0-9a-f]{40}', revision)):
        raise SystemExit('Missing rollout configuration or invalid full revision')

    start = time.monotonic()
    webhook = trigger(url, secret)
    applied = time.monotonic()
    reconcile = webhook == 'response lost' and os.environ.get('ALLOW_RECONCILE') == 'true'
    result = 'not checked'
    if webhook == 'accepted' or reconcile:
        result = 'matched' if confirm(health, build, revision) else 'timed out'
    verified = result == 'matched'
    if verified and reconcile:
        print('::warning::Dockhand response lost; confirmed distinct application via /healthz only.')
    summary = (f"- Dockhand: {webhook} ({applied - start:.1f}s)\n"
               f"- /healthz: {result} ({time.monotonic() - applied:.1f}s)\n"
               f"- Rollout: **{'confirmed' if verified else 'unconfirmed'}**")
    print(summary)
    if path := os.environ.get('GITHUB_STEP_SUMMARY'):
        with open(path, 'a') as output:
            print(summary, file=output)
    return 0 if verified else 1


if __name__ == '__main__':
    raise SystemExit(main())

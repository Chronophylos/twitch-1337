"""Let a release through only when CI passed on main for the commit it ships."""

import os
import subprocess
import sys
import time

from deploy import api, summary


# Every job of ci.yml except coverage, which must not hold up a release.
JOBS = ('changes', 'fmt', 'clippy', 'test', 'e2e', 'cargo deny')
APPEAR = 10 * 60
# Longer than ci.yml can run: two jobs in a row with a 15 minute limit each.
FINISH = 40 * 60


def latest(sha):
    """The push run of a commit, and the job results of its latest attempt."""
    runs = api(f'actions/workflows/ci.yml/runs?event=push&branch=main&head_sha={sha}')['workflow_runs']
    if not runs:
        return None, {}
    run = runs[0]
    # An attempt that re-runs only the failed jobs also lists the jobs that had passed.
    jobs = api(f"actions/runs/{run['id']}/attempts/{run['run_attempt']}/jobs?per_page=100")['jobs']
    return run, {job['name']: job['conclusion'] for job in jobs}


def decide(run, jobs):
    if run is None:
        return 'wait'
    results = [jobs.get(name) for name in JOBS]  # None: not finished, or not listed yet
    if set(results) == {'success'}:
        return 'pass'
    if results[0] == 'success' and set(results[1:]) == {'skipped'}:
        return 'parent'
    if run['status'] == 'completed' or None not in results or set(results) - {None, 'success', 'skipped'}:
        return 'block'
    return 'wait'


def gate(sha):
    start = time.monotonic()
    run, jobs = None, {}
    while True:
        try:
            run, jobs = latest(sha)
            verdict = decide(run, jobs)
            if verdict == 'parent':
                # Same code as the parent, whose CI may still have failed.
                summary(f"- [CI]({run['html_url']}) had no code to test at {sha}, so its parent commit decides.")
                sha = api(f'git/commits/{sha}')['parents'][0]['sha']
                continue
        except subprocess.SubprocessError as error:
            print(f'- GitHub API: {error}')
            verdict = 'wait'
        if verdict == 'pass':
            summary(f"- [CI]({run['html_url']}) passed at {sha}")
            return True
        waited = time.monotonic() - start
        if run is None and waited >= APPEAR:
            summary(f'::error::Release blocked: found no CI push run for {sha}. If GitHub was slow, use '
                    "'Re-run failed jobs' on this run. If the CI run was deleted, merge a new image change.")
            return False
        if verdict == 'block' or waited >= FINISH:
            reason = 'did not pass' if verdict == 'block' else f'did not finish within {FINISH // 60} minutes'
            unmet = ', '.join(f'{name}: {jobs.get(name) or "no result"}'
                              for name in JOBS if jobs.get(name) != 'success')
            summary(f"::error::Release blocked: CI {reason} at {sha} ({unmet}): {run['html_url']} - "
                    "If it was a temporary fault, re-run CI there until it passes, then use 'Re-run failed "
                    "jobs' on this run; the image is not rebuilt. Otherwise merge a fix.")
            return False
        print(f'- Waiting for CI at {sha}')
        time.sleep(20)


if __name__ == '__main__':
    sys.exit(not gate(os.environ['GITHUB_SHA']))

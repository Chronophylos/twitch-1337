from pathlib import Path
import re
import subprocess
import unittest
from unittest.mock import patch

import ci


GREEN = dict.fromkeys(ci.JOBS, 'success')
SKIPPED = dict.fromkeys(ci.JOBS, 'skipped') | {'changes': 'success'}


def found(jobs, status='completed'):
    return {'status': status, 'html_url': 'https://example.org/run'}, ci.required(jobs)


class Gate(unittest.TestCase):
    def setUp(self):
        self.now = 0
        self.enterContext(patch('ci.time.monotonic', lambda: self.now))
        self.enterContext(patch('ci.time.sleep', self.advance))
        self.enterContext(patch('builtins.print'))
        self.summary = self.enterContext(patch.object(ci, 'summary'))

    def advance(self, seconds):
        self.now += seconds

    def test_decision_per_run(self):
        for expected, status, jobs in [
            ('pass', 'completed', GREEN),
            ('pass', 'in_progress', GREEN | {'coverage': None}),
            ('pass', 'completed', GREEN | {'coverage': 'failure'}),
            ('pass', 'completed', GREEN | {'new job': 'success'}),
            ('wait', 'in_progress', GREEN | {'new job': None}),
            ('block', 'completed', GREEN | {'new job': 'failure'}),
            ('block', 'completed', SKIPPED | {'new job': 'failure'}),
            ('parent', 'completed', SKIPPED),
            ('parent', 'completed', SKIPPED | {'new job': 'skipped', 'coverage': 'skipped'}),
            ('wait', 'queued', {}),
            ('wait', 'in_progress', {'changes': 'success'}),
            ('wait', 'in_progress', GREEN | {'test': None}),
            ('block', 'in_progress', GREEN | {'test': None, 'fmt': 'failure'}),
            ('block', 'completed', GREEN | {'test': 'cancelled'}),
            ('block', 'completed', GREEN | {'test': 'timed_out'}),
            ('block', 'completed', {}),  # cancelled before any job started
            ('block', 'completed', SKIPPED | {'changes': 'failure'}),
            ('block', 'in_progress', GREEN | {'e2e': 'skipped', 'coverage': None}),
        ]:
            with self.subTest(expected=expected, status=status, jobs=jobs):
                self.assertEqual(ci.decide(*found(jobs, status)), expected)

    def test_only_the_push_run_and_its_latest_attempt_count(self):
        run = {'id': 7, 'run_attempt': 2}
        with patch.object(ci, 'api', side_effect=[
                {'workflow_runs': [run]}, {'jobs': [{'name': 'test', 'conclusion': 'success'}]}]) as api:
            self.assertEqual(ci.latest('abc'), (run, dict.fromkeys(ci.JOBS) | {'test': 'success'}))
        listed, jobs = [call.args[0] for call in api.call_args_list]
        self.assertIn('event=push&branch=main&head_sha=abc', listed)
        self.assertIn('runs/7/attempts/2/jobs', jobs)

    def test_waits_for_a_late_run_and_api_errors(self):
        with patch.object(ci, 'latest', side_effect=[
                (None, {}), *[found({}, 'in_progress')] * 40, subprocess.TimeoutExpired('gh', 30), found(GREEN)]):
            self.assertTrue(ci.gate('abc'))
            self.assertGreater(self.now, ci.APPEAR)

    def test_code_free_push_takes_the_result_of_the_code_it_carries(self):
        for parent, passes in [(GREEN, True), (GREEN | {'test': 'failure'}, False)]:
            runs = {'compose': found(SKIPPED), 'docs': found(SKIPPED), 'code': found(parent)}
            parents = {'git/commits/compose': 'docs', 'git/commits/docs': 'code'}
            with self.subTest(passes=passes), patch.object(ci, 'latest', runs.get), patch.object(
                    ci, 'api', lambda path: {'parents': [{'sha': parents[path]}]}):
                self.assertIs(ci.gate('compose'), passes)

    def test_missing_or_endless_run_blocks_with_instructions(self):
        for run, limit, text in [((None, {}), ci.APPEAR, 'no CI push run for abc'),
                                 (found({}, 'in_progress'), ci.FINISH, 'https://example.org/run')]:
            self.now = 0
            with self.subTest(text=text), patch.object(ci, 'latest', return_value=run):
                self.assertFalse(ci.gate('abc'))
                self.assertEqual(self.now, limit)
                self.assertIn(text, self.summary.call_args.args[0])

    def test_every_ci_job_is_required_except_coverage(self):
        workflow = (Path(__file__).parents[2] / '.github/workflows/ci.yml').read_text()
        parts = re.split(r'(?m)^  ([\w-]+):\n', workflow.split('\njobs:\n')[1])[1:]
        names = set()
        for job, body in zip(parts[::2], parts[1::2], strict=True):
            name = re.search(r'(?m)^    name: (.+)$', body)
            names.add(name[1] if name else job)
        self.assertEqual(names - {'coverage'}, set(ci.JOBS))


if __name__ == '__main__':
    unittest.main()

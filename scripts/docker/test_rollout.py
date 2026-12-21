import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import rollout


IDENTITY = {'build': '42.1', 'revision': 'a' * 40}
HEALTH = {'status': 'healthy', **IDENTITY}


def response(data, status=200, code=0, sent=100):
    body = data if isinstance(data, bytes) else json.dumps(data).encode()
    return subprocess.CompletedProcess([], code, body + f'\n{status:03} {sent}'.encode())


class RolloutTests(unittest.TestCase):
    def setUp(self):
        self.now = 0
        self.summary = Path(self.enterContext(tempfile.TemporaryDirectory())) / 'summary'
        self.enterContext(patch.dict(os.environ, {
            'DOCKHAND_WEBHOOK_URL': 'https://example.invalid/webhook',
            'DOCKHAND_WEBHOOK_SECRET': 'private-token',
            'HEALTH_URL': 'https://example.invalid/healthz',
            'BUILD': IDENTITY['build'], 'REVISION': IDENTITY['revision'],
            'GITHUB_STEP_SUMMARY': str(self.summary), 'ALLOW_RECONCILE': 'false',
        }, clear=True))
        self.log = self.enterContext(patch('sys.stdout', new_callable=io.StringIO))
        self.curl = self.enterContext(patch('rollout.subprocess.run'))
        self.enterContext(patch('rollout.time.monotonic', lambda: self.now))
        self.enterContext(patch('rollout.time.sleep', self.advance))

    def advance(self, seconds):
        self.now += seconds

    def test_retries_stale_and_transient_health_not_webhook(self):
        self.curl.side_effect = [
            response({'success': True, 'skipped': False}),
            response(HEALTH, 503), response(b'not JSON'), response([], 200),
            response(b'', 0, 28), response(dict(HEALTH, revision='a' * 7)),
            response(dict(HEALTH, build='42.0')), response(HEALTH),
        ]
        self.assertEqual(rollout.main(), 0)
        self.assertEqual(self.now, 18)
        webhook, *probes = [call.args[0] for call in self.curl.call_args_list]
        self.assertEqual(webhook[webhook.index('--connect-timeout') + 1], '10')
        self.assertEqual(webhook[webhook.index('--max-time') + 1], '120')
        for probe in probes:
            self.assertNotIn('POST', probe)
            self.assertNotIn('private-token', str(probe))
            self.assertEqual(probe[probe.index('--max-time') + 1], '3')
        self.assertIn('18.0s', self.summary.read_text())

    def test_explicit_errors_never_reconcile_or_log_response(self):
        os.environ['ALLOW_RECONCILE'] = 'true'
        for failure in [
            response({'success': False, 'error': 'sensitive'}),
            response({'success': True, 'skipped': True}), response({'success': 1}),
            response({'success': True}, 500), response(b'sensitive'), response({}),
            response({'success': False}, 200, 18), response(b'', 0, 28, sent=0),
            response(b'', 502, 28), response(b'', 0, 60),
        ]:
            with self.subTest(failure=failure):
                self.curl.reset_mock()
                self.curl.side_effect = [failure, response(HEALTH)]
                self.assertEqual(rollout.main(), 1)
                self.curl.assert_called_once()
        self.assertNotIn('sensitive', self.summary.read_text() + self.log.getvalue())

    def test_lost_response_requires_permission_and_identity(self):
        lost = response(b'', 0, 28)
        for permission in ('false', 'True', '1'):
            os.environ['ALLOW_RECONCILE'] = permission
            self.curl.side_effect = [lost, response(HEALTH)]
            self.assertEqual(rollout.main(), 1)
        os.environ['ALLOW_RECONCILE'] = 'true'
        self.curl.side_effect = [lost] + [response(dict(HEALTH, build='old'))] * 20
        self.assertEqual(rollout.main(), 1)
        self.assertEqual(self.now, 60)
        self.assertNotIn('::warning::', self.log.getvalue())
        self.curl.side_effect = [lost, response(HEALTH)]
        self.assertEqual(rollout.main(), 0)
        self.assertIn('::warning::', self.log.getvalue())

    def test_health_has_its_own_deadline_and_rejects_late_matches(self):
        def delayed(args, **kwargs):
            if 'POST' in args:
                self.advance(119)
                return response({'success': True})
            if self.now == 119:
                self.advance(3.5)
            elif self.now >= 176:
                self.assertEqual(float(args[args.index('--max-time') + 1]), 2.5)
                self.advance(2.51)
                return response(HEALTH)
            return response(b'', 503)

        self.curl.side_effect = delayed
        self.assertEqual(rollout.main(), 1)
        self.assertAlmostEqual(self.now, 179.01)
        self.assertIn('unconfirmed', self.summary.read_text())

    def test_invalid_identity_stops_before_deployment(self):
        os.environ['REVISION'] = 'a' * 7
        with self.assertRaises(SystemExit):
            rollout.main()
        self.curl.assert_not_called()

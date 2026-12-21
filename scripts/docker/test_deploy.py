import os
import unittest
from unittest.mock import patch

import deploy


def record(n, kind, state='success', **extra):
    payload = dict(kind=kind, digest=f'sha256:{n:064x}', build=f'b{n}.1', source=str(n),
                   revision=f'{n:040x}', baseline=str(n), compose='a', run=n, held=False)
    payload.update(extra)
    return dict(id=n, payload=payload, states={state: n})


class Policy(unittest.TestCase):
    def setUp(self):
        self.bootstrap = record(1, 'bootstrap')
        self.release = record(2, 'push')
        self.rows = [self.release, self.bootstrap]
        self.past = deploy.History(self.rows)
        self.current = self.release['payload']['digest']
        self.enterContext(patch.object(deploy, 'inputs', side_effect=lambda ref: {
            'docs': ('3', 'a'), 'stack': ('3', 'b'), 'config': ('2', 'b'),
        }.get(ref, (ref, 'a'))))
        self.enterContext(patch.dict(os.environ, GITHUB_SERVER_URL='https://example.org',
                                    GITHUB_REPOSITORY='org/repo', GITHUB_SHA='3', ACK='false'))
        self.enterContext(patch.dict(os.environ, GITHUB_REF='refs/heads/main', GITHUB_RUN_ATTEMPT='1'))
        self.emit = self.enterContext(patch.object(deploy, 'emit'))
        self.enterContext(patch.object(deploy, 'summary'))
        self.enterContext(patch.object(deploy, 'status'))
        self.enterContext(patch.object(deploy, 'api', return_value={'id': 4}))

    def test_rapid_pushes_do_not_lose_code_to_docs_or_compose(self):
        self.assertTrue(self.past.stale('push', 2, '2', '3'))
        self.assertFalse(self.past.stale('push', 3, '3', 'docs'))
        self.assertTrue(self.past.stale('push', 3, '3', 'stack'))
        with patch.object(deploy, 'history', return_value=self.rows), patch.dict(
                os.environ, GITHUB_EVENT_NAME='push', CODE='false', COMPOSE='true',
                GITHUB_SHA='stack', REHEARSE='false'):
            deploy.plan()
            self.emit.assert_called_with(deploy=True, code=True, compose=True)
            os.environ['COMPOSE'] = 'false'
            deploy.plan()
            self.assertFalse(self.emit.call_args.kwargs['code'])

    def test_only_a_rehearsal_builds_without_deploying(self):
        for event, rehearse in [('workflow_dispatch', True), ('workflow_dispatch', False), ('schedule', False)]:
            with self.subTest(event=event, rehearse=rehearse), patch.dict(
                    os.environ, GITHUB_EVENT_NAME=event, CODE='', COMPOSE='', REHEARSE=str(rehearse).lower()):
                deploy.plan()
                self.emit.assert_called_with(deploy=not rehearse, code=True, compose=False)
                os.environ['GITHUB_REF'] = 'refs/heads/feature'
                if not rehearse:
                    with self.assertRaisesRegex(ValueError, 'require main'):
                        deploy.plan()

    def test_manual_priority_and_rollback_hold(self):
        rollback = record(4, 'rollback', 'queued', held=True, baseline='3')
        past = deploy.History(self.rows + [rollback])
        self.assertTrue(past.stale('push', 3, '3', '3'))
        self.assertTrue(past.stale('workflow_dispatch', 3, '3', '3'))
        rollback['states'] = {'success': 5}
        held = deploy.History(self.rows + [rollback])
        self.assertTrue(held.stale('schedule', 6, '3', '3'))
        self.assertTrue(held.stale('push', 6, '3', 'docs'))
        self.assertFalse(held.stale('compose', 6, 'stack', 'stack'))
        self.assertFalse(held.stale('push', 6, '5', '5'))
        self.assertFalse(held.stale('workflow_dispatch', 6, '3', '3'))

    def test_partial_failure_and_inactive_success(self):
        self.release['states']['inactive'] = 5
        failed = record(3, 'push', 'failure')
        failed['states']['in_progress'] = 3
        past = deploy.History(self.rows + [failed])
        latest = failed['payload']['digest']
        self.assertEqual(past.target('rollback', latest)['digest'], self.current)
        self.assertEqual(past.target('redeploy', latest)['digest'], latest)
        with self.assertRaisesRegex(ValueError, 'unconfirmed'):
            past.target('compose', latest)
        self.assertEqual(self.past.target('rollback', self.current), self.bootstrap['payload'])

    def test_recovery_checks_follow_artifact_history(self):
        class Registry:
            def manifest(_, tag):
                return (self.current if tag == 'latest' else f'sha256:{int(tag[1]):064x}'), {}

        def artifact(image, digest):
            n = int(digest.split(':')[1], 16)
            return dict(build=f'b{n}.1', digest=digest, revision=f'{n:040x}')

        self.enterContext(patch.object(deploy, 'artifact', side_effect=artifact))
        def select(kind, past=self.past):
            deploy.request(past, Registry(), 'image', kind, '3', 7)
            return self.emit.call_args.kwargs['fresh']

        with self.assertRaisesRegex(ValueError, 'Acknowledge'):
            select('rollback')
        os.environ['ACK'] = 'true'
        self.assertFalse(select('rollback'))
        self.assertFalse(select('redeploy'))
        os.environ['BUILD'] = 'candidate-1-1'
        with self.assertRaisesRegex(ValueError, 'immutable'):
            select('deploy-build')
        os.environ['BUILD'] = 'b2.1'
        self.assertFalse(select('deploy-build'))
        os.environ['BUILD'] = 'b3.1'
        self.assertTrue(select('deploy-build'))
        self.assertTrue(select('deploy-build', deploy.History(self.rows + [record(3, 'push', 'failure')])))
        os.environ['BUILD'] = 'b1.1'
        with self.assertRaisesRegex(ValueError, 'retired'):
            select('deploy-build', deploy.History(self.rows + [record(3, 'push')]))

    def test_reconciliation_only_for_distinct_application_change(self):
        for compose, source, reconcile in [('a', '3', True), ('b', 'stack', False)]:
            change = record(3, 'push', 'queued', compose=compose, source=source)
            target = change['payload']['digest']
            past = deploy.History(self.rows + [change])
            with patch.object(deploy, 'tip', return_value=source), patch.object(deploy.subprocess, 'run'), \
                    patch.object(deploy, 'Registry') as registry:
                registry.manifest.side_effect = [(self.current, {}), (target, {}), (target, {})]
                deploy.apply(past, registry, 'image', 3)
                self.emit.assert_called_with(proceed=True, reconcile=reconcile)

    @patch('time.sleep')
    def test_stale_latest_after_promotion_does_not_abandon_the_rollout(self, sleep):
        change = record(3, 'push', 'queued')
        target = change['payload']['digest']
        past = deploy.History(self.rows + [change])
        with patch.object(deploy, 'tip', return_value='3'), patch.object(deploy.subprocess, 'run') as push, \
                patch.object(deploy, 'Registry') as registry:
            registry.manifest.side_effect = [(self.current, {}), (target, {}), (self.current, {}), (target, {})]
            deploy.apply(past, registry, 'image', 3)
            push.assert_called_once()
            self.emit.assert_called_with(proceed=True, reconcile=True)

            self.emit.reset_mock()
            registry.manifest.side_effect = lambda ref: (target if ref == 'b3.1' else self.current, {})
            with self.assertRaisesRegex(ValueError, 'does not read back'):
                deploy.apply(past, registry, 'image', 3)
            self.emit.assert_not_called()

    def test_old_run_cannot_replay_even_on_unchanged_source(self):
        self.assertTrue(self.past.stale('workflow_dispatch', 2, '2', '2'))
        with patch.dict(os.environ, GITHUB_RUN_ATTEMPT='2'):
            with self.assertRaisesRegex(ValueError, 'new recovery'):
                deploy.request(self.past, None, 'image', 'rollback', '2', 4)

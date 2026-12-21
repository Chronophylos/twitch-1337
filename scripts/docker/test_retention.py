"""Isolated package, manifest and deployment histories; never access GitHub."""

from datetime import UTC, datetime, timedelta
import json
import unittest
from unittest.mock import patch

import retention


NOW = datetime(2026, 12, 21, tzinfo=UTC)


def digest(n):
    return f'sha256:{n:064x}'


def version(n, *tags, hours=1000):
    return {'id': n, 'name': digest(n), 'created_at': (NOW - timedelta(hours=hours)).isoformat(),
            'metadata': {'container': {'tags': list(tags)}}}


def index(*children):
    return {'schemaVersion': 2, 'mediaType': retention.INDEXES[0],
            'manifests': [{'digest': digest(n)} for n in children]}


IMAGE = {'schemaVersion': 2, 'mediaType': retention.IMAGES[0], 'layers': []}


class Inventory(unittest.TestCase):
    def setUp(self):
        self.versions = [version(1, 'latest')]
        self.manifests = {}

    def manifest(self, ref):
        key = digest(1) if ref == 'latest' else ref
        return key, self.manifests.get(key, IMAGE)

    def expired(self, *production):
        result = retention.plan(self.versions, self, {digest(n) for n in production}, NOW,
                                lambda run, attempt: (run, attempt) == ('90', '2'))
        return [n for _, n in result]

    def test_union_of_newest_thirty_verified_and_recent_releases(self):
        self.versions.extend(version(i, f'b{i}.1', hours=1000 - i) for i in range(2, 34))
        self.versions.extend([version(34, 'b34'), version(35, 'b35', hours=48)])
        self.assertCountEqual(self.expired(2), [3, 34])
        self.versions.extend(version(i, f'b{i}.2', hours=720) for i in range(36, 67))
        self.assertCountEqual(self.expired(2), [*range(3, 35)])

    def test_active_attempt_young_and_shared_versions_survive(self):
        self.versions.extend([
            version(2, 'candidate-90-1'), version(3, 'candidate-90-2'),
            version(4, 'candidate-91-1', hours=24), version(5, 'candidate-92-1', hours=25),
            version(6, 'candidate-93-1', 'b93.1'), version(7, 'candidate-94-1', 'manual-pin'),
            version(8, hours=23), version(9, 'candidate-95-1'),
        ])
        self.assertCountEqual(self.expired(9), [2, 5])

    def test_nested_shared_children_buildkit_and_attached_attestations(self):
        self.versions.extend(version(n) for n in range(2, 10))
        self.versions.append(version(10, 'sha256-' + digest(1)[7:] + '.att'))
        self.manifests = {
            digest(1): index(2, 3), digest(2): index(4, 5),
            digest(6): index(4, 7), digest(8): {**IMAGE, 'subject': {'digest': digest(1)}},
            digest(10): index(9),
        }
        self.assertEqual(self.expired(), [6, 7])

    def test_incomplete_inventory_aborts_before_deletion(self):
        self.versions.append(version(2, 'candidate-1-1'))
        with self.assertRaises(ValueError):
            self.expired(99)
        for invalid in (index(99), index(), {'schemaVersion': 2, 'mediaType': 'unsupported'}):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                self.manifests[digest(1)] = invalid
                self.expired()
        self.manifests.clear()
        self.versions.pop(0)
        with self.assertRaises(ValueError):
            self.expired()


class Production(unittest.TestCase):
    def history(self, *deployments):
        records = []
        replies = {}
        for n, (kind, image, *states) in enumerate(deployments):
            records.append({'id': n, 'payload': {'kind': kind, 'digest': digest(image)}})
            replies[f'repos/o/r/deployments/{n}/statuses?per_page=100'] = [
                [{'state': state, 'id': n, 'created_at': NOW.isoformat()}] for state in states
            ] or [[]]
        replies['repos/o/r/deployments?environment=production&per_page=100'] = [
            [record] for record in records
        ] or [[]]

        def gh(args, timeout):
            return json.dumps(replies[args[-1]])

        with patch.object(retention.subprocess, 'check_output', gh):
            return retention.production_roots('o/r')

    def test_paged_inactive_success_retries_and_pending_requests(self):
        history = [('bootstrap', 1, 'inactive', 'success'), ('deploy', 2, 'inactive', 'success'),
                   ('retry', 2, 'success'), ('deploy', 3, 'failure'), ('rollback', 4, 'queued')]
        self.assertEqual(self.history(*history), {digest(1), digest(2), digest(4)})
        history.extend([('deploy', 5, 'success'), ('deploy', 6, 'success'), ('retry', 6, 'success')])
        self.assertEqual(self.history(*history), {digest(4), digest(5), digest(6)})

    def test_incomplete_history(self):
        self.assertIsNone(self.history())
        for row in [('bootstrap', 1), ('bootstrap', 1, 'inactive'), ('bootstrap', 1, 'failure'),
                    ('release', 2, 'success')]:
            with self.subTest(row=row), self.assertRaises(ValueError):
                self.history(row)

    @patch.dict(retention.os.environ, {'GITHUB_REPOSITORY': 'o/r', 'GITHUB_EVENT_NAME': 'schedule'}, clear=True)
    @patch.object(retention.subprocess, 'run')
    @patch.object(retention, 'Registry')
    @patch.object(retention, 'pages')
    def test_only_enabled_schedule_after_bootstrap_can_delete(self, pages, registry, delete):
        registry.return_value.manifest.side_effect = lambda ref: (digest(1) if ref == 'latest' else ref, IMAGE)
        records = [{'id': 1, 'payload': {'kind': 'bootstrap', 'digest': digest(1)}}]
        statuses = [{'state': 'success', 'id': 1, 'created_at': NOW.isoformat()}]
        inventory = [version(1, 'latest'), version(2, hours=24 * 365 * 10)]
        snapshot = [records, statuses, inventory]
        pages.side_effect = [[], inventory, *snapshot, [], *snapshot, *snapshot]
        retention.main()  # Pre-bootstrap inventory check.
        retention.main()  # Disabled schedule.
        retention.os.environ['GHCR_RETENTION_ENABLED'] = 'true'
        with self.assertRaises(SystemExit):
            retention.main()
        retention.os.environ['GITHUB_EVENT_NAME'] = 'workflow_dispatch'
        retention.main()
        delete.assert_not_called()
        retention.os.environ['GITHUB_EVENT_NAME'] = 'schedule'
        retention.main()
        delete.assert_called_once_with(
            ['gh', 'api', '--method', 'DELETE', 'users/o/packages/container/r/versions/2'],
            timeout=30, check=True,
        )


if __name__ == '__main__':
    unittest.main()

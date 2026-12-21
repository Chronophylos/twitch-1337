"""Plan GHCR retention by digest. Only an enabled weekly run may apply the plan."""

import base64
from datetime import UTC, datetime, timedelta
from graphlib import TopologicalSorter
import hashlib
import json
import os
import re
import subprocess
import time
from urllib.request import Request, urlopen


INDEXES = ('application/vnd.oci.image.index.v1+json',
           'application/vnd.docker.distribution.manifest.list.v2+json')
IMAGES = ('application/vnd.oci.image.manifest.v1+json',
          'application/vnd.docker.distribution.manifest.v2+json')


class Registry:
    def __init__(self, image):
        host, self.name = image.split('/', 1)
        if host != 'ghcr.io':
            raise ValueError('Expected a GHCR image')
        credentials = f"{os.environ['GITHUB_ACTOR']}:{os.environ['GH_TOKEN']}"
        auth = base64.b64encode(credentials.encode()).decode()
        request = Request(f'https://ghcr.io/token?service=ghcr.io&scope=repository:{self.name}:pull',
                          headers={'Authorization': f'Basic {auth}'})
        with urlopen(request, timeout=30) as response:
            self.token = json.load(response)['token']

    def manifest(self, ref):
        request = Request(f'https://ghcr.io/v2/{self.name}/manifests/{ref}', headers={
            'Authorization': f'Bearer {self.token}', 'Accept': ', '.join(INDEXES + IMAGES),
        })
        with urlopen(request, timeout=30) as response:
            data = response.read()
            digest = 'sha256:' + hashlib.sha256(data).hexdigest()
            if response.headers['Docker-Content-Digest'] != digest:
                raise ValueError(f'Invalid registry digest for {ref}')
            return digest, json.loads(data)


def await_tag(registry, ref, digest):
    """Wait for a pushed tag to read back: GHCR can briefly serve the previous answer."""
    for delay in (0, 1, 2, 4, 8, 15):
        time.sleep(delay)
        try:
            if registry.manifest(ref)[0] == digest:
                return
        except OSError as error:  # 404 while lagging, or a transient registry failure
            print(f'- Waiting for {ref}: {error}')
    raise ValueError(f'Pushed tag {ref} does not read back as {digest}')


def pages(path):
    result = subprocess.check_output(['gh', 'api', '--paginate', '--slurp', path], timeout=120)
    batches = json.loads(result)
    if not batches or not all(isinstance(batch, list) for batch in batches):
        raise ValueError(f'Invalid pagination for {path}')
    return [item for batch in batches for item in batch]


def digest_of(value):
    if not re.fullmatch('sha256:[0-9a-f]{64}', value):
        raise ValueError('Missing or invalid digest')
    return value


def production_roots(repo):
    """Every production payload includes kind and digest; success survives inactive."""
    endpoint = f'repos/{repo}/deployments'
    records = pages(f'{endpoint}?environment=production&per_page=100')
    if not records:
        return None
    roots = set()
    successes = []
    bootstrap = []
    for record in records:
        payload = record['payload']
        digest = digest_of(payload['digest'])
        if not isinstance(payload['kind'], str) or not payload['kind']:
            raise ValueError('Missing deployment kind')
        statuses = pages(f"{endpoint}/{record['id']}/statuses?per_page=100")
        states = {status['state'] for status in statuses} - {'inactive'}
        if not states or states - {'success', 'failure', 'error', 'queued', 'pending', 'in_progress'}:
            raise ValueError(f"Incomplete status history for deployment {record['id']}")
        if not states.intersection({'success', 'failure', 'error'}):
            roots.add(digest)
        if payload['kind'] == 'bootstrap':
            if 'success' not in states:
                raise ValueError('Unconfirmed bootstrap')
            bootstrap.append(digest)
        for status in statuses:
            if status['state'] == 'success':
                successes.append((datetime.fromisoformat(status['created_at']), status['id'], digest))
    if len(bootstrap) != 1:
        raise ValueError('Expected exactly one successful production bootstrap')
    # The bootstrap ages out once two distinct verified releases have succeeded.
    known_good = dict.fromkeys(d for _, _, d in sorted(successes, reverse=True))
    roots.update(list(known_good)[:2])
    if len(known_good) < 3:
        roots.update(bootstrap)
    return roots


def active(repo, run, attempt):
    path = f'repos/{repo}/actions/runs/{run}/attempts/{attempt}'
    result = json.loads(subprocess.check_output(['gh', 'api', path], timeout=30))
    return result['status'] != 'completed'


def plan(versions, registry, production, now, is_active):
    """Validate the entire snapshot before returning any package version for deletion."""
    roots = set(production)
    releases = {}
    candidates = []
    by_digest = {}
    tags = {}
    # Parent before child when deleting; never break an index on partial failure.
    order = TopologicalSorter()
    references = {}
    cutoff = now - timedelta(days=30)
    for version in versions:
        digest = digest_of(version['name'])
        if digest in by_digest or not isinstance(version['id'], int):
            raise ValueError('Invalid package version inventory')
        by_digest[digest] = version['id']
        created = datetime.fromisoformat(version['created_at'])
        if created >= now - timedelta(hours=24):
            roots.add(digest)
        aliases = version['metadata']['container']['tags']
        if not isinstance(aliases, list):
            raise ValueError('Missing package tags')
        for tag in aliases:
            if tag in tags:
                raise ValueError(f'Duplicate tag {tag}')
            tags[tag] = digest
            if re.fullmatch(r'b\d+\.\d+', tag):
                releases[digest] = (created, version['id'])
                if created >= cutoff:
                    roots.add(digest)
            elif re.fullmatch(r'b\d+', tag):
                if created >= cutoff:
                    roots.add(digest)
            elif match := re.fullmatch(r'candidate-(\d+)-(\d+)', tag):
                candidates.append((digest, *match.groups()))
            elif match := re.fullmatch(r'sha256-([0-9a-f]{64})(?:\.att|\.sig|\.sbom)?', tag):
                # OCI referrers fallback tag or a legacy cosign attachment.
                subject = 'sha256:' + match[1]
                references.setdefault(subject, set()).add(digest)
                references.setdefault(digest, set()).add(subject)
                order.add(subject, digest)
            else:
                roots.add(digest)  # latest and any tags not managed by this policy

    if len(set(by_digest.values())) != len(by_digest):
        raise ValueError('Duplicate package version ID')
    if registry.manifest('latest')[0] != tags.get('latest'):
        raise ValueError('Missing or inconsistent latest')
    roots.update(sorted(releases, key=releases.get, reverse=True)[:30])
    for digest, run, attempt in candidates:
        if digest not in roots and is_active(run, attempt):
            roots.add(digest)

    for digest in by_digest:
        actual, manifest = registry.manifest(digest)
        if actual != digest or manifest['schemaVersion'] != 2:
            raise ValueError(f'Invalid manifest {digest}')
        order.add(digest)
        if manifest['mediaType'] in INDEXES:
            if not manifest['manifests']:
                raise ValueError(f'Empty index {digest}')
            for descriptor in manifest['manifests']:
                child = digest_of(descriptor['digest'])
                references.setdefault(digest, set()).add(child)
                order.add(child, digest)
        elif manifest['mediaType'] not in IMAGES or not isinstance(manifest['layers'], list):
            raise ValueError(f'Unsupported manifest {digest}')
        if 'subject' in manifest:
            subject = digest_of(manifest['subject']['digest'])
            references.setdefault(subject, set()).add(digest)
            references.setdefault(digest, set()).add(subject)
            order.add(subject, digest)

    ordered = list(order.static_order())
    missing = (roots.union(ordered)) - by_digest.keys()
    if missing:
        raise ValueError(f'Incomplete package inventory: {sorted(missing)}')
    pending = list(roots)
    while pending:
        for child in references.get(pending.pop(), ()):
            if child not in roots:
                roots.add(child)
                pending.append(child)
    return [(d, by_digest[d]) for d in ordered if d not in roots]


def main():
    repo = os.environ['GITHUB_REPOSITORY']
    owner, package = repo.lower().split('/')
    path = f'users/{owner}/packages/container/{package}/versions'
    apply = os.getenv('GHCR_RETENTION_ENABLED') == 'true' and os.getenv('GITHUB_EVENT_NAME') == 'schedule'
    production = production_roots(repo)
    if production is None and apply:
        raise SystemExit('Missing production history; deletion prohibited')
    versions = pages(f'{path}?per_page=100')
    registry = Registry(f'ghcr.io/{repo.lower()}')
    expired = plan(versions, registry, production or set(), datetime.now(UTC),
                   lambda run, attempt: active(repo, run, attempt))
    if production is None:
        print(f'Dry run: inspected {len(versions)} versions. Awaiting bootstrap; deletion prohibited.')
        return
    print(f"{'Apply' if apply else 'Dry run'}: {len(expired)} of {len(versions)} versions expired.")
    for digest, version in expired:
        print(f'- {digest} (version {version})')
        if apply:
            subprocess.run(['gh', 'api', '--method', 'DELETE', f'{path}/{version}'],
                           timeout=30, check=True)


if __name__ == '__main__':
    main()

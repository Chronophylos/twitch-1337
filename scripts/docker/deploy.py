"""Plan, record, and serialize production requests. Only apply may change latest."""

import json
import os
import re
import subprocess
import sys
from functools import cache

from retention import Registry, digest_of, pages


MANUAL = {'rollback', 'deploy-build', 'redeploy'}


def api(path, **body):
    args = ['gh', 'api', f"repos/{os.environ['GITHUB_REPOSITORY']}/{path}"]
    if body:
        args += ['--input', '-']
    return json.loads(subprocess.check_output(args, input=json.dumps(body).encode() if body else None,
                                              timeout=30))


def emit(**fields):
    with open(os.environ['GITHUB_OUTPUT'], 'a') as output:
        for key, value in fields.items():
            if isinstance(value, bool):
                value = str(value).lower()
            if '\n' in str(value) or '\r' in str(value):
                raise ValueError('Invalid output')
            print(f'{key}={value}', file=output)


def summary(line):
    print(line)
    with open(os.environ['GITHUB_STEP_SUMMARY'], 'a') as output:
        print(line, file=output)


@cache
def inputs(ref):
    # Compare tree objects, not the compare endpoint's truncated list of files.
    tree = api(f'git/trees/{ref}')
    if tree['truncated']:
        raise ValueError('Incomplete tree')
    files = {item['path']: item['sha'] for item in tree['tree']}
    return ([files[name] for name in ('crates', 'Cargo.lock', 'Cargo.toml', 'Dockerfile',
                                      '.dockerignore', 'rust-toolchain.toml', '.cargo')],
            files['compose.yaml'])


def tip():
    return api('git/ref/heads/main')['object']['sha']


def history():
    endpoint = f"repos/{os.environ['GITHUB_REPOSITORY']}/deployments"
    records = pages(f'{endpoint}?environment=production&per_page=100')
    for record in records:
        states = pages(f"{endpoint}/{record['id']}/statuses?per_page=100")
        record['states'] = {s['state']: s['id'] for s in reversed(states)}
    return records


class History:
    def __init__(self, records):
        self.records = records
        self.good = {}
        self.last = None
        self.manual = 0
        applied = 0
        for record in sorted(records, key=lambda r: r['states'].get('success', 0)):
            p, states = record['payload'], record['states']
            if p['kind'] in MANUAL:
                self.manual = max(self.manual, p['run'])
            if 'success' in states:
                self.good.pop(p['digest'], None)
                self.good[p['digest']] = p
            started = states.get('in_progress', states.get('success', 0))
            if started > applied:
                applied = started
                self.last = p
                self.confirmed = 'success' in states
        self.bootstrap, = [r['payload'] for r in records if r['payload']['kind'] == 'bootstrap'
                           and 'success' in r['states']]
        self.current = next(reversed(self.good.values()))

    def target(self, kind, latest):
        if kind == 'compose' and (not self.confirmed or latest != self.current['digest']):
            raise ValueError('Production unconfirmed; use explicit redeploy or rollback')
        if kind == 'rollback':
            for digest in reversed(self.good):
                if digest != latest:
                    return self.good[digest]
            raise ValueError('No previous distinct known-good release')
        if kind in ('redeploy', 'compose'):
            for p in (self.last, self.current):
                if latest == p['digest']:
                    return p
            raise ValueError('Unknown promoted digest')
        raise ValueError('Unknown operation')

    def stale(self, kind, run, source, head):
        if run < self.manual or run <= self.last['run']:
            return True
        if kind in MANUAL:
            return False
        if inputs(source) != inputs(head):
            return True
        if kind == 'schedule' and self.last['held']:
            return True
        if kind == 'push' and inputs(self.last['baseline'])[0] == inputs(head)[0]:
            return True
        return False


def plan():
    event = os.environ['GITHUB_EVENT_NAME']
    managed = os.environ['MANAGED'] == 'true' and os.environ['REHEARSE'] != 'true'
    if managed and os.environ['GITHUB_REF'] != 'refs/heads/main':
        raise ValueError('Managed releases require main')
    code = event != 'push' or os.environ['CODE'] == 'true'
    compose = os.environ['COMPOSE'] == 'true'
    if managed and event == 'push' and (code or compose):
        past = History(history())
        source = os.environ['GITHUB_SHA']
        code = inputs(past.last['baseline'])[0] != inputs(source)[0]
        compose = inputs(source)[1] != past.current['compose']
    emit(managed=managed, candidate=managed or event == 'schedule' or os.environ['REHEARSE'] == 'true',
         code=code, compose=compose)


def artifact(image, digest):
    info = json.loads(subprocess.check_output(['docker', 'buildx', 'imagetools', 'inspect',
                      f'{image}@{digest}', '--format', '{{json .Image}}'], timeout=60))
    labels = info['config']['Labels']
    return dict(build=labels['org.opencontainers.image.version'],
                revision=labels['org.opencontainers.image.revision'], digest=digest)


def status(number, state):
    api(f'deployments/{int(number)}/statuses', state=state, auto_inactive=False,
        log_url=f"{os.environ['GITHUB_SERVER_URL']}/{os.environ['GITHUB_REPOSITORY']}/actions/runs/{os.environ['GITHUB_RUN_ID']}")


def request(past, registry, image, kind, source, run):
    if kind in MANUAL and os.environ.get('GITHUB_RUN_ATTEMPT', '1') != '1':
        raise ValueError('Start a new recovery dispatch instead of rerunning an old one')
    latest = registry.manifest('latest')[0]
    build = os.getenv('BUILD', '')
    if kind in ('deploy-build', 'push', 'schedule', 'workflow_dispatch'):
        if not re.fullmatch(r'b[0-9]+\.[0-9]+', build):
            raise ValueError('Select an immutable release, not a candidate')
        digest = registry.manifest(build)[0]
        if kind != 'deploy-build' and digest != os.environ['DIGEST']:
            raise ValueError('Verified digest changed')
    else:
        target = past.target(kind, latest)
        digest, build = target['digest'], target['build']
    selected = artifact(image, digest_of(digest))
    if selected['build'] != build or not re.fullmatch('[0-9a-f]{40}', selected['revision']):
        raise ValueError('Invalid artifact identity')
    if kind not in MANUAL | {'compose'} and selected['revision'] != source:
        raise ValueError('Unexpected release revision')
    if digest == past.bootstrap['digest'] and len(past.good) >= 3:
        raise ValueError('Legacy recovery exception has retired')
    compose = inputs(source)[1]
    if kind in ('rollback', 'deploy-build'):
        previous = past.good.get(digest, {})
        known = previous.get('confirmed_compose')
        if known != compose:
            old = previous.get('source', selected['revision'])
            summary(f'::warning::Applied Compose differs or is unconfirmed. Review expected configuration: '
                    f"{os.environ['GITHUB_SERVER_URL']}/{os.environ['GITHUB_REPOSITORY']}/compare/{old}...{source}")
            if os.getenv('ACK') != 'true':
                raise ValueError('Acknowledge Compose differences or missing evidence before recovery')
    # Rollback consumes the current source without claiming its binary is running.
    keep = kind in ('compose', 'redeploy')
    payload = dict(selected, kind=kind, source=source, compose=compose, confirmed_compose=None,
                   baseline=past.last['baseline'] if keep else source, run=run,
                   held=past.last['held'] if keep else kind in ('rollback', 'deploy-build'))
    result = api('deployments', ref=source, environment='production', auto_merge=False,
                 required_contexts=[], payload=payload, production_environment=True)
    number = result['id']
    status(number, 'queued')
    emit(number=number, fresh=kind == 'deploy-build' and digest not in past.good, **selected)
    summary(f"- Request {number}: {kind} {build} `{digest}` at {selected['revision']}")


def apply(past, registry, image, number):
    record, = [r for r in past.records if r['id'] == number]
    p = record['payload']
    kind, digest = p['kind'], p['digest']
    head = tip()
    if set(record['states']) != {'queued'}:
        raise ValueError('Already attempted; use a new manual dispatch')
    if past.stale(kind, p['run'], p['source'], head):
        summary('- Superseded before promotion; retained the verified release.')
        status(number, 'error')
        return
    if p['compose'] != inputs(head)[1]:
        raise ValueError('Compose changed after request; dispatch again')
    latest = registry.manifest('latest')[0]
    if kind not in ('compose', 'redeploy') and registry.manifest(p['build'])[0] != digest:
        raise ValueError('Selected release no longer matches its verified tag')
    if kind in ('compose', 'redeploy') and past.target(kind, latest)['digest'] != digest:
        raise ValueError('Promoted image changed; dispatch again')
    if digest == past.bootstrap['digest'] and len(past.good) >= 3:
        raise ValueError('Retired bootstrap')
    previous = past.current
    summary(f"- Previous known-good: {previous['build']} `{previous['digest']}`")
    status(number, 'in_progress')
    if latest != digest:
        subprocess.run(['docker', 'buildx', 'imagetools', 'create', '--prefer-index=false',
                        '--tag', f'{image}:latest', f'{image}@{digest}'], check=True, timeout=120)
        if registry.manifest('latest')[0] != digest:
            raise ValueError('Promotion digest mismatch')
    emit(proceed=True, reconcile=past.confirmed and latest == previous['digest'] and digest != latest
         and p['build'] != previous['build'] and p['compose'] == previous['compose'])


if __name__ == '__main__':
    command = sys.argv[1]
    env = os.environ
    if command == 'plan':
        plan()
    elif command == 'tip':
        emit(stale=inputs(env['GITHUB_SHA']) != inputs(tip()))
    elif command == 'finish':
        status(env['NUMBER'], 'success' if env['RESULT'] == 'success' else 'failure')
    else:
        image = env['IMAGE']
        past = History(history())
        registry = Registry(image)
        if command == 'request':
            request(past, registry, image, env['OPERATION'], env['GITHUB_SHA'], int(env['GITHUB_RUN_ID']))
        elif command == 'apply':
            apply(past, registry, image, int(env['NUMBER']))
        else:
            raise ValueError(command)

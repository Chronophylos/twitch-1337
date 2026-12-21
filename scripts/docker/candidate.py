"""Check the AMD64 candidate and publish its verified tag, never latest."""

import argparse
import json
import os
import re
import subprocess
from urllib.error import HTTPError

from retention import Registry, await_tag, digest_of
from smoke import smoke


def evidence(sbom, provenance):
    if not provenance['SLSA']['buildDefinition']['internalParameters']['buildConfig']['llbDefinition']:
        raise ValueError('Missing BuildKit max provenance')
    crates = {
        ref['referenceLocator']
        for package in sbom['SPDX']['packages']
        for ref in package.get('externalRefs', [])
        if ref['referenceType'] == 'purl' and ref['referenceLocator'].startswith('pkg:cargo/')
    }
    for name in ('twitch-1337', 'twitch-1337-core', 'twitch-1337-web', 'tokio', 'rustls'):
        if not any(p.startswith(f'pkg:cargo/{name}@') for p in crates):
            raise ValueError(f'SPDX missing Rust package: {name}')
    return len(crates)


def verify(image, digest):
    def inspect(ref, *args):
        return json.loads(subprocess.check_output([
            'docker', 'buildx', 'imagetools', 'inspect', f'{image}@{ref}', *args,
        ], timeout=120))

    index = inspect(digest, '--raw')
    runtime, = [entry for entry in index['manifests']
                if entry['platform']['os'] == 'linux' and entry['platform']['architecture'] == 'amd64']
    manifest = inspect(runtime['digest'], '--raw')
    size = sum(layer['size'] for layer in manifest['layers'])
    count = evidence(inspect(digest, '--format', '{{json .SBOM}}'),
                     inspect(digest, '--format', '{{json .Provenance}}'))
    print(f'- Compressed runtime layers: {size:,} bytes')
    print(f'- BuildKit max provenance and SPDX verified ({count} Rust packages)')


def release(registry, image, digest, candidate, build):
    if not re.fullmatch(r'b\d+\.\d+', build) or not re.fullmatch(r'candidate-\d+-\d+', candidate):
        raise ValueError('Invalid release identity')
    if registry.manifest(candidate)[0] != digest:
        raise ValueError('Candidate digest changed')
    try:
        current, _ = registry.manifest(build)
    except HTTPError as error:
        if error.code != 404:
            raise
        error.close()
        # ghcr-artifacts serializes the absence check and the exact index copy.
        subprocess.run(['docker', 'buildx', 'imagetools', 'create', '--tag', f'{image}:{build}',
                        f'{image}@{digest}'], check=True, timeout=120)
        await_tag(registry, build, digest)
        current = digest
    if current != digest:
        raise ValueError(f'Release tag {build} refers to another digest')
    print(f'- Verified release: {image}:{build} ({digest})')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('operation', choices=['check', 'release'])
    image = os.environ['IMAGE']
    digest = digest_of(os.environ['DIGEST'])
    if parser.parse_args().operation == 'check':
        repo = os.environ['GITHUB_REPOSITORY']
        revision = os.environ.get('REVISION') or os.environ['GITHUB_SHA']
        subprocess.run(['gh', 'attestation', 'verify', f'oci://{image}@{digest}', '--repo', repo,
                        '--signer-workflow', f'{repo}/.github/workflows/docker.yml',
                        '--source-ref', 'refs/heads/main', '--source-digest', revision],
                       timeout=120, check=True)
        smoke(f'{image}@{digest}', os.environ['BUILD'], revision)
        verify(image, digest)
    else:
        release(Registry(image), image, digest, os.environ['CANDIDATE'], os.environ['BUILD'])

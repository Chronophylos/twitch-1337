"""Check a locally loaded PR image or pull an exact release digest before testing it."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import zlib


CONFIG = Path(__file__).resolve().parents[2] / 'crates/twitch-1337/config.toml.example'


def run(*args):
    return subprocess.check_output(args, text=True, timeout=120).strip()


def check_binary(binary):
    if 'INTERP' in run('readelf', '-l', binary) or 'NEEDED' in run('readelf', '-d', binary):
        raise SystemExit('Expected a static executable')
    inventory = binary.with_suffix('.dep')
    run('objcopy', '--dump-section', f'.dep-v0={inventory}', binary, os.devnull)
    packages = json.loads(zlib.decompress(inventory.read_bytes()))['packages']
    names = {p['name'] for p in packages}
    missing = {'twitch-1337', 'twitch-1337-core', 'twitch-1337-web', 'tokio'} - names
    if missing:
        raise SystemExit(f'Incomplete cargo-auditable inventory: missing {sorted(missing)}')
    return len(packages)


def smoke(image, build, revision):
    if '@sha256:' in image:
        run('docker', 'pull', '--platform', 'linux/amd64', image)
    info, = json.loads(run('docker', 'image', 'inspect', image))
    config = info['Config']
    expected = {
        'platform': ('linux/amd64', f"{info['Os']}/{info['Architecture']}"),
        'user': ('65532:65532', config['User']),
        'entrypoint': (['/twitch-1337'], config['Entrypoint']),
        'healthcheck': (['CMD', '/twitch-1337', '--healthcheck'], config['Healthcheck']['Test']),
        'build': (build, config['Labels']['org.opencontainers.image.version']),
        'revision': (revision, config['Labels']['org.opencontainers.image.revision']),
    }
    for field, (want, actual) in expected.items():
        if actual != want:
            raise SystemExit(f'{field}: expected {want}, got {actual}')

    # Use the inspected image ID throughout, even if a local tag moves.
    image_id = info['Id']
    with tempfile.TemporaryDirectory() as tmp:
        binary = Path(tmp) / 'twitch-1337'
        container = run('docker', 'create', '--network=none', image_id)
        try:
            run('docker', 'cp', f'{container}:/twitch-1337', binary)
        finally:
            run('docker', 'rm', container)
        packages = check_binary(binary)
        size = binary.stat().st_size

    # Docker creates a fresh writable data directory for each one-shot process.
    probe = [
        'docker', 'run', '--rm', '--network=none', '--read-only', '--cap-drop=ALL',
        '--security-opt=no-new-privileges', '--tmpfs=/data:uid=65532,gid=65532,mode=0700',
        '--mount', f'type=bind,src={CONFIG},dst=/data/config.toml,readonly', image_id,
    ]
    identity = run(*probe, '--self-check')
    if f'build={build} revision={revision}' not in identity.splitlines():
        raise SystemExit('Runtime build identity does not match image labels')
    run(*probe, '--healthcheck')
    print(f'- Static executable: {size:,} bytes ({packages} audited packages)')
    print('- Image metadata, build identity, offline self-check and healthcheck passed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('image')
    parser.add_argument('build')
    parser.add_argument('revision')
    smoke(**vars(parser.parse_args()))

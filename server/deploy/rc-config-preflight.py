#!/usr/bin/env python3
"""Offline RC configuration check; see --help for inputs and limitations."""
import argparse
import hashlib
import ipaddress
import json
import os
import sys

TAG = 'ssync-server:rc-6f23a8a'
ARCHIVE_SHA = '7f5866f3c5a912279848ac329c1fe9f411355b51c543168568a8abb24ab3d06c'
IMAGE_ID = 'sha256:6c94576bc8bbc2c3925b878e1e29e983026bda4ebbeaaa785f51975e2d554c64'
ALT_TAG = 'ssync-server:rc-5fd3ee9d-offline-alt'
ALT_ARCHIVE_SHA = '31fd5486cb776d96913b12e3cb5cdbbc4b7882a6c016ea8b409f1fa0b1be696b'
ALT_IMAGE_ID = 'sha256:b88138a1d544f40618cf25ba67fbcd5824ca2d9fee4eb87c344ec6cdd1f8bbdf'
# Exact values rendered by tracked deploy/compose.yaml + deploy/compose.rc.yaml. Compose folds
# env_file into environment, so an exact match also rejects env_file additions.
ENVIRONMENT = {'SSYNC_RUN': 'container', 'SSYNC_TOKENS_FILE': '/run/secrets/ssync-tokens'}
RESTART = 'unless-stopped'
LOGGING = {'driver': 'json-file', 'options': {'max-file': '3', 'max-size': '10m'}}


def check(archive, compose, inspect, selected_image, authorized_ip):
    if selected_image == TAG:
        archive_sha, image_id = ARCHIVE_SHA, IMAGE_ID
    elif selected_image == ALT_TAG:
        archive_sha, image_id = ALT_ARCHIVE_SHA, ALT_IMAGE_ID
    else:
        raise ValueError('SSYNC_IMAGE must explicitly select a pinned RC profile')
    digest = hashlib.sha256()
    with open(archive, 'rb') as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(block)
    if digest.hexdigest() != archive_sha:
        raise ValueError('archive SHA-256 mismatch')
    if not isinstance(inspect, list) or len(inspect) != 1 or inspect[0].get('Id') != image_id or selected_image not in (inspect[0].get('RepoTags') or []):
        raise ValueError('image inspect ID or tag mismatch')
    ip = ipaddress.ip_address(authorized_ip)
    if ip.is_unspecified or ip.is_multicast:
        raise ValueError('authorized bind must be a unicast, non-wildcard IP')
    if set(compose) - {'name', 'services', 'networks'}:
        raise ValueError('unexpected top-level configuration')
    services = compose.get('services', {})
    if set(services) != {'server'}:
        raise ValueError('expected only the server service')
    server = services['server']
    if server.get('image') != selected_image:
        raise ValueError('rendered image does not match the explicitly selected RC profile')
    if 'build' in server:
        raise ValueError('service build must be absent to prevent rebuild')
    if server.get('pull_policy') != 'never':
        raise ValueError('pull_policy must be never to prevent pull or rebuild')
    allowed = {'image', 'pull_policy', 'restart', 'logging', 'ports', 'command', 'entrypoint', 'environment', 'volumes', 'networks', 'stop_grace_period', 'stop_signal'}
    if set(server) - allowed:
        raise ValueError('unexpected service configuration')
    # Compose normalizes the implicit network to exactly this shape; anything else is a change.
    name = compose.get('name')
    if (not isinstance(name, str) or not name or
            compose.get('networks') != {'default': {'name': name + '_default', 'ipam': {}}} or
            server.get('networks') != {'default': None}):
        raise ValueError('expected only the implicit default network')
    if server.get('command') is not None:
        raise ValueError('unexpected command')
    # `compose config` re-escapes each literal `$` as `$$`; the container receives a single `$`.
    entrypoint = ['/bin/sh', '-ec', 'test "$$SSYNC_RUN" = container || { echo "Set SSYNC_RUN=container for Compose" >&2; exit 1; }; exec /usr/local/bin/ssync-server "$$@"', 'ssync-server']
    if server.get('entrypoint') != entrypoint:
        raise ValueError('unexpected entrypoint (expected the `$$`-escaped form printed by compose config)')
    ports = server.get('ports', [])
    if len(ports) != 1:
        raise ValueError('expected exactly one published port')
    port = ports[0]
    if set(port) - {'mode', 'host_ip', 'target', 'published', 'protocol'} or port.get('mode', 'ingress') != 'ingress':
        raise ValueError('unexpected published port options')
    if (ipaddress.ip_address(port.get('host_ip', '0.0.0.0')) != ip or
            str(port.get('published')) != '8787' or port.get('target') != 8787 or
            port.get('protocol', 'tcp') != 'tcp'):
        raise ValueError('published port does not match authorized bind')
    volumes = server.get('volumes', [])
    if len(volumes) != 2 or {v.get('target') for v in volumes} != {'/data', '/run/secrets/ssync-tokens'}:
        raise ValueError('expected data and token bind mounts only')
    for volume in volumes:
        source = volume.get('source', '')
        token = volume['target'] == '/run/secrets/ssync-tokens'
        # Compose omits a false read_only, and an omitted create_host_path means "create":
        # only an explicit false is accepted for the latter.
        if (set(volume) - {'type', 'source', 'target', 'read_only', 'bind'} or
                volume.get('type') != 'bind' or not os.path.isabs(source) or
                volume.get('bind') != {'create_host_path': False} or
                volume.get('read_only', False) is not token or
                not (os.path.isfile(source) if token else os.path.isdir(source))):
            raise ValueError('invalid or missing data/token bind mount')
    if server.get('environment') != ENVIRONMENT:
        raise ValueError('server environment must exactly match tracked Compose (no extra keys or env_file values)')
    if server.get('restart') != RESTART:
        raise ValueError('restart policy must match tracked Compose')
    if server.get('logging') != LOGGING:
        raise ValueError('logging must match tracked Compose')
    if server.get('stop_grace_period') != '40s' or server.get('stop_signal', 'SIGTERM') != 'SIGTERM':
        raise ValueError('unexpected stop settings')


def main():
    parser = argparse.ArgumentParser(description='Offline check of a pinned RC archive, image inspect and rendered Compose JSON (from deploy/compose.yaml with deploy/compose.rc.yaml). Does not deploy or guarantee that inputs remain unchanged. Supply trusted snapshots from the intended host; never include token contents. SSYNC_IMAGE must explicitly select a pinned profile and match the value used to render Compose.')
    parser.add_argument('--archive', required=True, help='path to the private docker-save archive')
    parser.add_argument('--compose-json', required=True, help='rendered Compose config as JSON')
    parser.add_argument('--image-inspect-json', required=True, help='image inspect JSON for the selected tag')
    parser.add_argument('--authorized-ip', required=True, help='operator-authorized host IP')
    args = parser.parse_args()
    try:
        with open(args.compose_json, encoding='utf-8') as f:
            compose = json.load(f)
        with open(args.image_inspect_json, encoding='utf-8') as f:
            inspect = json.load(f)
        check(args.archive, compose, inspect, os.environ.get('SSYNC_IMAGE'), args.authorized_ip)
    except (OSError, ValueError, TypeError, KeyError, AttributeError) as exc:
        print(f'RC preflight failed: {exc}', file=sys.stderr)
        return 1
    print('RC config-only preflight passed; recheck at point of use. No deployment authorized.')
    return 0


if __name__ == '__main__':
    sys.exit(main())

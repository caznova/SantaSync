#!/usr/bin/env python3
import copy
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

spec = importlib.util.spec_from_file_location('preflight', Path(__file__).with_name('rc-config-preflight.py'))
preflight = importlib.util.module_from_spec(spec)
spec.loader.exec_module(preflight)


class PreflightTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        self.archive = root / 'archive.tar'
        self.archive.write_bytes(b'synthetic archive')
        self.old_sha = preflight.ARCHIVE_SHA
        preflight.ARCHIVE_SHA = hashlib.sha256(b'synthetic archive').hexdigest()
        self.addCleanup(setattr, preflight, 'ARCHIVE_SHA', self.old_sha)
        data = root / 'data'
        data.mkdir()
        token = root / 'token'
        token.touch()
        self.root, self.data, self.token = root, data, token
        # Shape as printed by `docker compose config --format json` (Compose v5.7.0).
        self.compose = {'name': 'deploy', 'networks': {'default': {'name': 'deploy_default', 'ipam': {}}}, 'services': {'server': {
            'image': preflight.TAG,
            'pull_policy': 'never',
            'restart': 'unless-stopped',
            'logging': {'driver': 'json-file', 'options': {'max-file': '3', 'max-size': '10m'}},
            'command': None,
            'networks': {'default': None},
            'entrypoint': ['/bin/sh', '-ec', 'test "$$SSYNC_RUN" = container || { echo "Set SSYNC_RUN=container for Compose" >&2; exit 1; }; exec /usr/local/bin/ssync-server "$$@"', 'ssync-server'],
            'ports': [{'mode': 'ingress', 'host_ip': '100.64.1.2', 'published': '8787', 'target': 8787, 'protocol': 'tcp'}],
            'volumes': [
                {'type': 'bind', 'source': str(data), 'target': '/data', 'bind': {'create_host_path': False}},
                {'type': 'bind', 'source': str(token), 'target': '/run/secrets/ssync-tokens', 'read_only': True, 'bind': {'create_host_path': False}},
            ],
            'environment': {'SSYNC_RUN': 'container', 'SSYNC_TOKENS_FILE': '/run/secrets/ssync-tokens'},
            'stop_grace_period': '40s',
        }}}
        self.inspect = [{'Id': preflight.IMAGE_ID, 'RepoTags': [preflight.TAG]}]

    def check(self, selected=preflight.TAG):
        preflight.check(self.archive, self.compose, self.inspect, selected, '100.64.1.2')

    def test_valid(self):
        self.check()

    def test_default_profile_pins_unchanged(self):
        self.assertEqual(preflight.TAG, 'ssync-server:rc-6f23a8a')
        self.assertEqual(self.old_sha, '7f5866f3c5a912279848ac329c1fe9f411355b51c543168568a8abb24ab3d06c')
        self.assertEqual(preflight.IMAGE_ID, 'sha256:6c94576bc8bbc2c3925b878e1e29e983026bda4ebbeaaa785f51975e2d554c64')

    def test_alternate_profile_is_explicit_and_pinned(self):
        original_archive_sha = preflight.ALT_ARCHIVE_SHA
        original = copy.deepcopy(self.compose)
        preflight.ALT_ARCHIVE_SHA = hashlib.sha256(b'synthetic archive').hexdigest()
        self.compose['services']['server']['image'] = preflight.ALT_TAG
        self.inspect = [{'Id': preflight.ALT_IMAGE_ID, 'RepoTags': [preflight.ALT_TAG]}]
        try:
            preflight.check(self.archive, self.compose, self.inspect, preflight.ALT_TAG, '100.64.1.2')

            for inspect in ([{'Id': preflight.IMAGE_ID, 'RepoTags': [preflight.ALT_TAG]}],
                            [{'Id': preflight.ALT_IMAGE_ID, 'RepoTags': [preflight.TAG]}], []):
                with self.subTest(inspect=inspect), self.assertRaises(ValueError):
                    preflight.check(self.archive, self.compose, inspect, preflight.ALT_TAG, '100.64.1.2')

            self.inspect = [{'Id': preflight.IMAGE_ID, 'RepoTags': [preflight.TAG]}]
            with self.assertRaises(ValueError):
                preflight.check(self.archive, self.compose, self.inspect, preflight.TAG, '100.64.1.2')

            self.inspect = [{'Id': preflight.ALT_IMAGE_ID, 'RepoTags': [preflight.ALT_TAG]}]
            self.compose['services']['server']['image'] = preflight.TAG
            with self.assertRaises(ValueError):
                preflight.check(self.archive, self.compose, self.inspect, preflight.ALT_TAG, '100.64.1.2')

            self.compose = original
            self.archive.write_bytes(b'wrong synthetic archive')
            with self.assertRaises(ValueError):
                preflight.check(self.archive, self.compose, self.inspect, preflight.ALT_TAG, '100.64.1.2')
        finally:
            preflight.ALT_ARCHIVE_SHA = original_archive_sha

    def test_missing_or_stale_selection(self):
        for tag in (None, '', 'ssync-server:local', 'ssync-server:rc-c16801cb-canonical',
                    'ssync-server:rc-c16801cb-integrated-44b2cf92'):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                self.check(tag)

    def test_wrong_image_or_tag(self):
        for inspect in ([{'Id': 'sha256:wrong', 'RepoTags': [preflight.TAG]}],
                        [{'Id': preflight.IMAGE_ID, 'RepoTags': ['ssync-server:local']}],
                        [{'Id': 'sha256:cda174fec1a44fa943849097e81d43f8e130d4ec7231d74d9526a303af5890e0',
                          'RepoTags': ['ssync-server:rc-c16801cb-integrated-44b2cf92']}], []):
            self.inspect = inspect
            with self.assertRaises(ValueError):
                self.check()

    def test_archive_mismatch(self):
        self.archive.write_bytes(b'wrong')
        with self.assertRaises(ValueError):
            self.check()
        # Any other archive than the pinned one — e.g. the previous RC archive — is rejected.
        self.archive.write_bytes(b'synthetic archive')
        preflight.ARCHIVE_SHA = self.old_sha
        with self.assertRaises(ValueError):
            self.check()
        preflight.ARCHIVE_SHA = hashlib.sha256(b'synthetic archive').hexdigest()

    def test_bad_config(self):
        original = copy.deepcopy(self.compose)
        mutations = [
            lambda s: s.update(image='ssync-server:local'),
            lambda s: s.update(build={'context': '..'}),
            lambda s: s.update(build=None),
            lambda s: s.pop('pull_policy'),
            lambda s: s.update(pull_policy='missing'),
            lambda s: s.update(pull_policy='always'),
            lambda s: s.update(pull_policy='build'),
            lambda s: s['ports'][0].update(host_ip='0.0.0.0'),
            lambda s: s['ports'][0].update(host_ip='100.64.1.3'),
            lambda s: s['volumes'][0].update(source='/nonexistent/ssync-data'),
            lambda s: s['volumes'][1].update(read_only=False),
            lambda s: s.update(stop_grace_period='10s'),
            lambda s: s.update(stop_signal='SIGKILL'),
            lambda s: s.update(network_mode='host'),
            lambda s: s['volumes'][0].update(bind={}),
            lambda s: s['volumes'][1].pop('bind'),
            lambda s: s['volumes'][0]['bind'].update(create_host_path=True),
            lambda s: s['volumes'][0]['bind'].update(propagation='shared'),
            lambda s: s['volumes'][0].update(read_only=True),
            lambda s: s['volumes'][1].pop('read_only'),
            lambda s: s['volumes'].append(dict(s['volumes'][0], target='/extra')),
            lambda s: s['ports'][0].update(mode='host'),
            lambda s: s['ports'][0].pop('host_ip'),
            lambda s: s['ports'].append(dict(s['ports'][0], published='8788')),
            lambda s: s.update(command=['--listen', '0.0.0.0:1']),
            lambda s: s.update(networks={'default': None, 'other': None}),
            lambda s: s.update(networks={'default': {'aliases': ['x']}}),
            lambda s: s.update(entrypoint=[e.replace('$$', '$') for e in s['entrypoint']]),
            lambda s: s.update(entrypoint=[e.replace('$$', '$$$$') for e in s['entrypoint']]),
            lambda s: s['environment'].update(SSYNC_DATA_DIR='/tmp/x'),
            lambda s: s['environment'].update(SSYNC_ENABLE_GC_SWEEP='1'),
            lambda s: s['environment'].update(SSYNC_LISTEN=None),
            lambda s: s['environment'].pop('SSYNC_TOKENS_FILE'),
            lambda s: s.update(environment=list(s['environment'])),
            lambda s: s.pop('environment'),
            lambda s: s.update(env_file=None),
            lambda s: s.update(restart='no'),
            lambda s: s.update(restart='always'),
            lambda s: s.pop('restart'),
            lambda s: s.update(logging={'driver': 'none'}),
            lambda s: s['logging']['options'].update({'max-size': '1g'}),
            lambda s: s['logging']['options'].update(compress='false'),
            lambda s: s['logging'].pop('options'),
            lambda s: s.pop('logging'),
        ]
        for mutate in mutations:
            self.compose = copy.deepcopy(original)
            mutate(self.compose['services']['server'])
            with self.subTest(mutation=mutate), self.assertRaises(ValueError):
                self.check()
        top = [
            lambda c: c['networks']['default'].update(external=True),
            lambda c: c['networks']['default'].update(driver='macvlan'),
            lambda c: c['networks']['default'].update(name='shared'),
            lambda c: c['networks'].update(other={'name': 'deploy_other', 'ipam': {}}),
            lambda c: c.update(volumes={'v': {}}),
            lambda c: c.pop('networks'),
        ]
        for mutate in top:
            self.compose = copy.deepcopy(original)
            mutate(self.compose)
            with self.subTest(mutation=mutate), self.assertRaises(ValueError):
                self.check()

    def test_omitted_false_read_only(self):
        self.assertNotIn('read_only', self.compose['services']['server']['volumes'][0])
        self.check()

    def render(self, override=None, include_rc_override=True, **env):
        """Config-only render of tracked Compose files; contacts no engine, starts nothing."""
        (self.root / 'empty.env').touch()
        files = ['-f', str(Path(__file__).with_name('compose.yaml'))]
        if include_rc_override:
            files += ['-f', str(Path(__file__).with_name('compose.rc.yaml'))]
        if override:
            (self.root / 'override.yaml').write_text(override)
            files += ['-f', str(self.root / 'override.yaml')]
        full = {'PATH': os.environ['PATH'], 'HOME': os.environ.get('HOME', ''), 'SSYNC_IMAGE': preflight.TAG,
                'SSYNC_TAILSCALE_IP': '100.64.1.2', 'SSYNC_RUN': 'container',
                'SSYNC_HOST_DATA_DIR': str(self.data), 'SSYNC_HOST_TOKENS_FILE': str(self.token)}
        full.update(env)
        full = {k: v for k, v in full.items() if v is not None}
        out = subprocess.run(['docker', 'compose', '--env-file', str(self.root / 'empty.env'), *files, 'config', '--format', 'json'],
                             env=full, check=True, capture_output=True, text=True).stdout
        self.compose = json.loads(out)

    @unittest.skipUnless(shutil.which('docker'), 'docker compose not available')
    def test_actual_compose_render(self):
        # Production defaults in compose.yaml alone remain intact and are rejected by RC preflight.
        self.render(include_rc_override=False, SSYNC_IMAGE=None)
        server_prod = self.compose['services']['server']
        self.assertEqual(server_prod['image'], 'ssync-server:local')
        self.assertIn('build', server_prod)
        self.assertNotIn('pull_policy', server_prod)
        with self.assertRaises(ValueError):
            self.check()
        self.render(include_rc_override=False)
        with self.assertRaises(ValueError):
            self.check()

        # With compose.rc.yaml, unset SSYNC_IMAGE fails at config render time.
        with self.assertRaises(subprocess.CalledProcessError):
            self.render(SSYNC_IMAGE=None)

        # Valid RC config-only render passes.
        self.render()
        self.assertNotIn('build', self.compose['services']['server'])
        self.assertEqual(self.compose['services']['server']['pull_policy'], 'never')
        self.check()

        # Negative controls on actual Compose rendering: build/pull, tag, bind, mount, stop, network.
        bad = [
            ('services: {server: {build: {context: ..}}}', {}),
            ('services: {server: {pull_policy: missing}}', {}),
            ('services: {server: {pull_policy: always}}', {}),
            ('services: {server: {pull_policy: build}}', {}),
            ('services: {server: {pull_policy: !reset null}}', {}),
            (None, {'SSYNC_IMAGE': 'ssync-server:local'}),
            (None, {'SSYNC_IMAGE': 'ssync-server:rc-c16801cb-canonical'}),
            (None, {'SSYNC_IMAGE': 'ssync-server:rc-c16801cb-integrated-44b2cf92'}),
            (None, {'SSYNC_TAILSCALE_IP': '0.0.0.0'}),
            (None, {'SSYNC_TAILSCALE_IP': '100.64.1.3'}),
            (None, {'SSYNC_RUN': 'host'}),
            (None, {'SSYNC_HOST_DATA_DIR': str(self.root / 'missing')}),
            (None, {'SSYNC_HOST_TOKENS_FILE': str(self.root / 'missing')}),
            (None, {'SSYNC_HOST_DATA_DIR': str(self.token)}),
            (None, {'SSYNC_HOST_TOKENS_FILE': str(self.data)}),
            ('services: {server: {volumes: [{type: bind, source: %s, target: /data, bind: {create_host_path: true}}]}}' % self.data, {}),
            ('services: {server: {volumes: [{type: bind, source: %s, target: /run/secrets/ssync-tokens, read_only: true, bind: {create_host_path: true}}]}}' % self.token, {}),
            ('services: {server: {volumes: [{type: bind, source: %s, target: /run/secrets/ssync-tokens, read_only: false, bind: {create_host_path: false}}]}}' % self.token, {}),
            ('services: {server: {volumes: [{type: bind, source: %s, target: /data, read_only: true, bind: {create_host_path: false}}]}}' % self.data, {}),
            ('services: {server: {volumes: ["%s:/extra"]}}' % self.data, {}),
            ('services: {server: {stop_grace_period: 10s}}', {}),
            ('services: {server: {stop_grace_period: !reset null}}', {}),
            ('services: {server: {stop_signal: SIGKILL}}', {}),
            ('services: {server: {stop_signal: SIGINT}}', {}),
            ('services: {server: {ports: ["8788:8787"]}}', {}),
            ('services: {server: {network_mode: host}}', {}),
            ('services: {server: {networks: [other]}}\nnetworks: {other: {}}', {}),
            ('networks: {default: {external: true, name: shared}}', {}),
            ('services: {server: {command: ["--x"]}}', {}),
            ('services: {server: {privileged: true}}', {}),
        ]
        for override, env in bad:
            self.render(override, **env)
            with self.subTest(override=override, env=env), self.assertRaises(ValueError):
                self.check()
        self.assertEqual(list(self.root.glob('missing*')), [])

    @unittest.skipUnless(shutil.which('docker'), 'docker compose not available')
    def test_actual_compose_render_exact_environment_restart_logging(self):
        # Tracked compose.yaml + compose.rc.yaml render exactly these values.
        self.render()
        server = self.compose['services']['server']
        self.assertEqual(server['environment'], {'SSYNC_RUN': 'container', 'SSYNC_TOKENS_FILE': '/run/secrets/ssync-tokens'})
        self.assertEqual(server['restart'], 'unless-stopped')
        self.assertEqual(server['logging'], {'driver': 'json-file', 'options': {'max-file': '3', 'max-size': '10m'}})
        self.assertNotIn('env_file', server)
        self.check()

        # Synthetic env_file with a non-secret override; Compose folds it into environment.
        env_file = self.root / 'extra.env'
        env_file.write_text('SSYNC_DATA_DIR=/tmp/x\n')
        bad = [
            ('services: {server: {environment: {SSYNC_DATA_DIR: /tmp/x}}}', {}),
            ('services: {server: {environment: {SSYNC_ENABLE_GC_SWEEP: "1"}}}', {}),
            ('services: {server: {environment: [SSYNC_LISTEN]}}', {}),
            ('services: {server: {env_file: [%s]}}' % env_file, {}),
            ('services: {server: {restart: "no"}}', {}),
            ('services: {server: {restart: always}}', {}),
            ('services: {server: {restart: !reset null}}', {}),
            ('services: {server: {logging: {driver: none}}}', {}),
            ('services: {server: {logging: {options: {max-size: 1g}}}}', {}),
            ('services: {server: {logging: !reset null}}', {}),
        ]
        for override, env in bad:
            self.render(override, **env)
            with self.subTest(override=override, env=env), self.assertRaises(ValueError):
                self.check()


if __name__ == '__main__':
    unittest.main()

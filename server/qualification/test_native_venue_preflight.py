import argparse
import hashlib
import json
import os
import tempfile
import unittest

import native_venue_preflight as p

MI = '36 25 259:1 / {mp} rw,noatime - {fs} /dev/nvme0n1p1 rw,{so}\n'


def h(b):
    return hashlib.sha256(b).hexdigest()


class Preflight(unittest.TestCase):
    def build(self, fs='ext4', so='data=ordered', disk='nvme0n1', rot='0', load='0.10 0 0 1/1 1',
              work_name='w', euid=1000, ratio=4.0, quota=False, uuid=None, binhash=None):
        t = tempfile.mkdtemp()
        self.addCleanup(lambda: __import__('shutil').rmtree(t))
        mnt = os.path.realpath(os.path.join(t, 'mnt'))
        os.makedirs(mnt)
        os.makedirs(t + '/proc/self')
        open(t + '/proc/self/mountinfo', 'w').write(MI.format(mp=mnt, fs=fs, so=so))
        open(t + '/proc/loadavg', 'w').write(load + '\n')
        devdir = '%s/sys/devices/%s' % (t, disk)
        os.makedirs(devdir + '/queue')
        part = devdir + '/%sp1' % disk
        os.makedirs(part)
        open(part + '/partition', 'w').write('1')
        open(devdir + '/queue/rotational', 'w').write(rot)
        os.makedirs(t + '/sys/dev/block')
        os.symlink(part, t + '/sys/dev/block/259:1')
        os.makedirs(t + '/uuid')
        os.symlink('../../' + disk + 'p1', t + '/uuid/AAAA')
        os.makedirs(t + '/bin')
        open(t + '/bin/srv', 'wb').write(b'srv')
        open(t + '/Cargo.lock', 'wb').write(b'lock')
        man = {'source_sha': 'a' * 40, 'baseline_sha': 'b' * 40, 's1_min_ratio': ratio,
               'cargo_lock_sha256': h(b'lock'), 'binaries': {'srv': binhash or h(b'srv')}}
        json.dump(man, open(t + '/m.json', 'w'))
        a = argparse.Namespace(manifest=t + '/m.json', mount=mnt, work=mnt + '/' + work_name,
                               bin_dir=t + '/bin', lock=t + '/Cargo.lock', max_load1=1.0,
                               venue_uuid=uuid, quota=quota, proc=t + '/proc', sys=t + '/sys',
                               dev_by_uuid=t + '/uuid')
        return p.run(a, euid=euid, uname='Linux'), a

    def failed(self, r):
        return {c['check'] for c in r['checks'] if not c['ok']}

    def test_pass(self):
        r, _ = self.build(uuid='AAAA')
        self.assertEqual(self.failed(r), set(), r)
        self.assertTrue(r['ok'])
        self.assertFalse(r['qualification_result'])

    def test_rejects(self):
        self.assertIn('native_fstype', self.failed(self.build(fs='btrfs')[0]))
        self.assertIn('barriers_on', self.failed(self.build(so='nobarrier')[0]))
        self.assertIn('physical_nvme', self.failed(self.build(disk='dm-0')[0]))
        self.assertIn('physical_nvme', self.failed(self.build(disk='md0')[0]))
        self.assertIn('non_rotational', self.failed(self.build(rot='1')[0]))
        self.assertIn('quiet_load1', self.failed(self.build(load='5.0 0 0 1/1 1')[0]))
        self.assertIn('non_root', self.failed(self.build(euid=0)[0]))
        self.assertIn('binary_sha256:srv', self.failed(self.build(binhash='0' * 64)[0]))
        self.assertIn('venue_uuid', self.failed(self.build(uuid='BBBB')[0]))
        self.assertIn('quota_mount_option', self.failed(self.build(quota=True)[0]))
        self.assertNotIn('quota_mount_option', self.failed(self.build(quota=True, so='usrquota')[0]))

    def test_ro_nested_uuid(self):
        self.assertIn('mount_read_write', self.failed(self.build(so='ro')[0]))
        self.assertIn('venue_uuid', self.failed(self.build(uuid='../AAAA')[0]))
        r, a = self.build()
        mi = open(a.proc + '/self/mountinfo').read()
        sub = a.mount + '/sub'
        os.makedirs(sub)
        open(a.proc + '/self/mountinfo', 'a').write(
            '37 36 8:1 / %s rw - tmpfs tmpfs rw\n' % sub)
        a.work = sub + '/w'
        self.assertIn('work_parent_same_mount', self.failed(p.run(a, euid=1000, uname='Linux')))

    def test_work_rules(self):
        self.assertIn('work_short_for_control_sock', self.failed(self.build(work_name='x' * 90)[0]))
        r, a = self.build()
        os.makedirs(a.work)
        self.assertIn('work_absent', self.failed(p.run(a, euid=1000, uname='Linux')))

    def test_manifest_s1_ratio_optional(self):
        absent = object()

        def run_with(v):
            _, a = self.build()
            m = json.load(open(a.manifest))
            if v is absent:
                del m['s1_min_ratio']
            else:
                m['s1_min_ratio'] = v
            json.dump(m, open(a.manifest, 'w'))
            return p.run(a, euid=1000, uname='Linux')

        for good in (absent, 4.0, 2.5, 4, 1e-9, 10 ** 400):
            self.assertEqual(self.failed(run_with(good)), set())
        for bad in (None, True, '4.0', 0, -1, float('nan'), float('inf')):
            with self.assertRaises(p.Usage):
                run_with(bad)

    def test_never_creates_work(self):
        r, a = self.build()
        self.assertFalse(os.path.lexists(a.work))


if __name__ == '__main__':
    unittest.main()

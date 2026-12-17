"""Controller handshake regression: no emulator, no production state mutation."""
import contextlib
import json
import tempfile
from collections import Counter
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import run
from wire import Cut


class SafKillBarrierTests(unittest.TestCase):
    def exercise(self, *, ack_count=4, blocked=True, ready=True, bytes_done=16 << 20,
                 stale_token=False, closed=False, arm_threshold=4):
        r = run.Run.__new__(run.Run)
        r.args = {}; r.results = []
        cut = Cut('/v1/blobs/', arm_threshold, 'PUT')
        cut.skip = 4  # The mutable countdown cannot stand in for the arm-time threshold.
        cut.acked = {str(i) for i in range(ack_count)}
        if blocked:
            cut.blocked.set()
        if closed:
            cut.closed.set()
        import threading
        r.wire = Mock(lock=threading.Lock(), cut=cut,
                      upload_replies=Counter((path, 201) for path in cut.acked))
        process = Mock(returncode=0)
        process.poll.return_value = None
        calls = []
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / '01-startSafBeforeProcessKill.txt'

            @contextlib.contextmanager
            def instrument(device, cmd, output):
                # The retained failure: Running was transient before the held PUT.
                output.write('INSTRUMENTATION_STATUS: uploadBarrierState=Running:16777216\n')
                output.flush()
                yield process

            def call(*args, **kwargs):
                calls.append(args)
                if args[:4] == ('shell', 'run-as', run.PKG, 'touch'):
                    self.assertTrue(cut.blocked.is_set())
                    self.assertEqual(len(cut.acked), 4)
                    token = 'stale' if stale_token else args[4].removeprefix('cache/test-saf-kill-')
                    if ready:
                        with log.open('a') as out:
                            out.write(f'INSTRUMENTATION_STATUS: journaledBytes={bytes_done}\n'
                                      f'INSTRUMENTATION_STATUS: safKillBarrierReady={token}\n'
                                      'INSTRUMENTATION_STATUS: ownedPid=1234\n')
                if len(args) == 2 and args[1].startswith('tr -d'):
                    return run.PKG
                if args == ('shell', 'kill', '-9', '1234'):
                    with log.open('a') as out:
                        out.write('Process crashed\n')
                return ''

            r.d = Mock(adb=['owned-adb'], call=Mock(side_effect=call))

            def bounded_until(description, seconds, check):
                for _ in range(3):
                    if check():
                        return
                raise RuntimeError('Timed out: ' + description)

            with patch.object(run, 'OUT', Path(tmp)), \
                    patch.object(run, 'instrumentation', instrument), \
                    patch.object(run, 'until', bounded_until), \
                    patch.object(run, 'text', return_value='uptime'):
                try:
                    r.test('startSafBeforeProcessKill', interrupt='kill -9', cut=cut, retain_cut=True)
                except (RuntimeError, AssertionError):
                    self.assertNotIn(('shell', 'kill', '-9', '1234'), calls)
                    self.assertFalse((Path(tmp) / 'saf-kill-barrier.json').exists())
                    raise
            receipt = json.loads((Path(tmp) / 'saf-kill-barrier.json').read_text())
            self.assertEqual(receipt['distinct_paths_with_201'], 4)
            self.assertIn(f'safKillBarrierReady={receipt["fresh_running_receipt"]}', log.read_text())
        self.assertIn(('shell', 'kill', '-9', '1234'), calls)
        self.assertTrue(r.results[0]['passed'])
        r.wire.disarm.assert_not_called()

    def test_transient_running_waits_for_held_put_then_fresh_device_observation(self):
        self.exercise()

    def test_no_inflight_put_cannot_kill(self):
        with self.assertRaises(RuntimeError):
            self.exercise(blocked=False)

    def test_three_or_five_acks_cannot_kill(self):
        for count in (3, 5):
            with self.subTest(count=count), self.assertRaises(AssertionError):
                self.exercise(ack_count=count)

    def test_wrong_arm_threshold_cannot_kill_even_with_four_acks(self):
        with self.assertRaises(AssertionError):
            self.exercise(arm_threshold=3)

    def test_missing_device_running_receipt_cannot_kill(self):
        with self.assertRaises(RuntimeError):
            self.exercise(ready=False)

    def test_stale_receipt_cannot_kill(self):
        with self.assertRaises(RuntimeError):
            self.exercise(stale_token=True)

    def test_closed_cut_cannot_kill(self):
        with self.assertRaises(AssertionError):
            self.exercise(closed=True)

    def test_insufficient_durable_progress_cannot_kill(self):
        with self.assertRaises(AssertionError):
            self.exercise(bytes_done=(16 << 20) - 1)


if __name__ == '__main__':
    unittest.main()

import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import run


class LogBoundaryTest(unittest.TestCase):
    def test_waits_for_writer_to_observe_barrier_when_first_marker_is_lost(self):
        d = run.Device.__new__(run.Device)
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'OUT', Path(tmp)):
            path = Path(tmp) / 'logcat-test.txt'
            path.write_text('earlier evidence\n')
            def send(*args):
                if d.call.call_count == 2:
                    with path.open('a') as f: print(args[-1], file=f)
            d.call = Mock(side_effect=send)
            def observe(description, seconds, check):
                self.assertTrue(any(check() for _ in range(4)), description)
            with patch.object(run, 'until', side_effect=observe):
                d.log_boundary(Mock(poll=lambda: None), 'test', 'end')
            self.assertIn('earlier evidence\nssync-capture-test-end-', path.read_text())

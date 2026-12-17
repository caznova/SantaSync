import subprocess
import unittest
from unittest.mock import Mock, patch

import guard


class GuardTest(unittest.TestCase):
    def test_original_failure_reproduced_offline(self):
        spawn = Mock(return_value=Mock())
        lookup = Mock(side_effect=FileNotFoundError(2, 'No such file or directory', 'lsof'))
        with self.assertRaises(FileNotFoundError):
            spawn(['fake-emulator'])
            lookup(['lsof'])
        spawn.assert_called_once()
        lookup.assert_called_once_with(['lsof'])

    def test_no_pid_signals_or_adb_commands(self):
        child = Mock()
        child.wait.side_effect = [subprocess.TimeoutExpired('driver', 1), 0]
        child.poll.return_value = None
        spawn = Mock(return_value=child)
        with patch.object(guard.os, 'kill') as kill, \
                patch.object(guard.subprocess, 'run') as commands:
            self.assertEqual(guard.run(['driver'], 1, which=lambda name, path: '/fake/' + name, spawn=spawn), 124)
        spawn.assert_called_once_with(['driver'])
        kill.assert_not_called()
        commands.assert_not_called()

    def test_missing_lsof_refuses_before_spawn(self):
        spawn = Mock()
        with self.assertRaisesRegex(guard.PreflightError, 'lsof'):
            guard.run(['driver'], 10, path='/offline', which=lambda name, path: None if name == 'lsof' else '/fake/' + name, spawn=spawn)
        spawn.assert_not_called()

    def test_invalid_timeout_or_grace_is_rejected_before_preflight(self):
        for field in ('timeout', 'grace'):
            for value in (float('nan'), float('inf'), float('-inf'), 0):
                with self.subTest(field=field, value=value):
                    deadlines = dict(timeout=1.5, grace=0.5)
                    deadlines[field] = value
                    lookup = Mock(return_value='/offline/tool')
                    spawn = Mock(return_value=Mock())
                    with self.assertRaises(ValueError):
                        guard.run(['driver'], path='/offline', which=lookup, spawn=spawn, **deadlines)
                    lookup.assert_not_called()
                    spawn.assert_not_called()

    def test_positive_finite_timeout_and_grace_reach_child_wait(self):
        child = Mock()
        child.wait.side_effect = [subprocess.TimeoutExpired('driver', 1.5), 0]
        child.poll.return_value = 0
        lookup = Mock(return_value='/offline/tool')
        spawn = Mock(return_value=child)
        self.assertEqual(guard.run(['driver'], 1.5, path='/offline', which=lookup, spawn=spawn, grace=0.5), 124)
        spawn.assert_called_once_with(['driver'])
        self.assertEqual([call.kwargs for call in child.wait.call_args_list], [{'timeout': 1.5}, {'timeout': 0.5}])
        child.terminate.assert_not_called()
        child.kill.assert_not_called()

    def test_timeout_only_stops_owned_child(self):
        child = Mock()
        child.wait.side_effect = [subprocess.TimeoutExpired('driver', 10), subprocess.TimeoutExpired('driver', 2), -9]
        child.poll.return_value = None
        spawn = Mock(return_value=child)
        result = guard.run(['driver'], 10, path='/offline', which=lambda name, path: '/fake/' + name, spawn=spawn, grace=2)
        self.assertEqual(result, 124)
        child.terminate.assert_called_once_with()
        child.kill.assert_called_once_with()
        self.assertEqual(child.wait.call_count, 3)

    def test_success_never_signals_other_processes(self):
        child = Mock()
        child.wait.return_value = 0
        self.assertEqual(guard.run(['driver'], 10, which=lambda name, path: '/fake/' + name, spawn=Mock(return_value=child)), 0)
        child.terminate.assert_not_called()
        child.kill.assert_not_called()

    def test_uncertain_child_not_claimed_stopped(self):
        child = Mock()
        child.wait.side_effect = [subprocess.TimeoutExpired('driver', 10)] * 3
        child.poll.return_value = None
        with self.assertRaisesRegex(RuntimeError, 'not confirmed'):
            guard.run(['driver'], 10, which=lambda name, path: '/fake/' + name, spawn=Mock(return_value=child))

    def test_failed_preflight_lists_missing_dependencies(self):
        spawn = Mock()
        with self.assertRaisesRegex(guard.PreflightError, 'adb.*lsof'):
            guard.run(['driver'], 1, which=lambda name, path: None, spawn=spawn)
        spawn.assert_not_called()

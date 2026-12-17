import subprocess as sp
import unittest
from unittest.mock import Mock, patch

from run import Device


HOME = 'com.android.launcher3/com.android.launcher3.uioverrides.QuickstepLauncher'
NEW = ('new.frro', 'STATE_ENABLED')


class BootTest(unittest.TestCase):
    def device(self, state='STATE_ENABLED'):
        device = Device.__new__(Device)
        device.adb = ['unused']
        device.palette = Mock(return_value=('new.frro', state))
        self.focus = HOME
        self.responses = {
            ('getprop', 'sys.boot_completed'): '1',
            ('getprop', 'sys.user.0.ce_available'): 'true',
            ('am', 'get-started-user-state', '0'): 'RUNNING_UNLOCKED',
            ('wm', 'size'): 'Physical size: 320x640',
        }
        self.drop_input = False

        def call(*args, **kw):
            cmd = args[1:]
            if cmd == ('id', '-u'): return '0'
            if cmd == ('dumpsys', 'window', 'displays'):
                return f'mCurrentFocus=Window{{123 u0 {self.focus}}}' if self.focus else 'mCurrentFocus=null'
            if not self.drop_input:
                if cmd[:2] == ('input', 'swipe'): self.focus = 'NotificationShade'
                if cmd in (('input', 'keyevent', 'KEYCODE_BACK'),
                           ('input', 'keyevent', 'KEYCODE_HOME')): self.focus = HOME
            return self.responses.get(cmd, '')

        device.call = Mock(side_effect=call)
        return device

    def ready(self, device, previous=None, start=0, deadline=180):
        self.clock = start
        def sleep(seconds):
            self.clock += seconds
        with patch('run.time.monotonic', side_effect=lambda: self.clock), patch('run.time.sleep', side_effect=sleep):
            return device.boot_ready(previous, deadline)

    def inputs(self, device):
        return [c.args[2:] for c in device.call.call_args_list if c.args[:2] == ('shell', 'input')]

    def test_first_boot_positive_enabled_and_disabled(self):
        for state in ('STATE_ENABLED', 'STATE_DISABLED'):
            with self.subTest(state=state):
                device = self.device(state)
                self.assertTrue(self.ready(device))
                self.assertEqual(device.palette.call_count, 2)
                self.assertTrue(all(0 < c.kwargs['deadline'] <= 180 for c in device.call.call_args_list))
                self.assertEqual([c.kwargs['deadline'] for c in device.call.call_args_list
                                  if c.args[:2] == ('shell', 'input')], [3, 3])

    def test_fail_closed_properties_focus_size_and_missing_palette(self):
        for key, value in [
            (('getprop', 'sys.boot_completed'), ''),
            (('getprop', 'sys.user.0.ce_available'), 'false'),
            (('am', 'get-started-user-state', '0'), 'RUNNING_LOCKED'),
            (('am', 'get-started-user-state', '0'), 'Unknown command'),
            (('wm', 'size'), ''),
        ]:
            with self.subTest(key=key):
                device = self.device()
                self.responses[key] = value
                self.assertFalse(self.ready(device))
        for focus in (None, 'NotificationShade', 'Application Not Responding: com.android.systemui',
                      'com.android.settings/.Settings'):
            device = self.device()
            self.focus = focus
            if focus == 'NotificationShade': self.drop_input = True
            self.assertFalse(self.ready(device))
            if focus != 'NotificationShade': self.assertEqual(self.inputs(device), [])
        device = self.device()
        device.palette.return_value = None
        self.assertFalse(self.ready(device))

    def test_boot_completed_and_fresh_enabled_palette_without_input_fail(self):
        device = self.device()
        self.drop_input = True
        self.assertFalse(self.ready(device))
        self.assertEqual([c[0] for c in self.inputs(device)], ['swipe', 'keyevent', 'swipe'])
        self.assertEqual(self.clock, 6)

    def test_back_not_delivered_fails(self):
        device = self.device()
        original = device.call.side_effect
        def call(*args, **kw):
            if args == ('shell', 'input', 'keyevent', 'KEYCODE_BACK'): return ''
            return original(*args, **kw)
        device.call.side_effect = call
        self.assertFalse(self.ready(device))
        self.assertEqual([c[-1] for c in self.inputs(device)], ['400', 'KEYCODE_BACK', 'KEYCODE_HOME', '400', 'KEYCODE_BACK'])
        self.assertEqual(self.clock, 6)

    def test_lost_swipe_or_back_recovers_in_same_probe_from_known_launcher(self):
        for lost in ('swipe', 'KEYCODE_BACK'):
            with self.subTest(lost=lost):
                device = self.device()
                original = device.call.side_effect
                dropped = False
                def call(*args, **kw):
                    nonlocal dropped
                    if args[:2] == ('shell', 'input') and lost in args and not dropped:
                        dropped = True
                        return ''
                    return original(*args, **kw)
                device.call.side_effect = call
                self.assertTrue(self.ready(device))
                expected = ['400', 'KEYCODE_HOME', '400', 'KEYCODE_BACK']
                if lost == 'KEYCODE_BACK': expected.insert(1, 'KEYCODE_BACK')
                self.assertEqual([c[-1] for c in self.inputs(device)], expected)
                self.assertEqual(self.clock, 3)

    def test_fault_or_wrong_launcher_during_probe_gets_no_recovery_input(self):
        for window in ('Application Error: com.android.systemui', None,
                       'com.android.launcher3/.WrongLauncher'):
            with self.subTest(window=window):
                device = self.device()
                original = device.call.side_effect
                def call(*args, **kw):
                    if args[-1] == 'KEYCODE_BACK':
                        self.focus = window
                        return ''
                    return original(*args, **kw)
                device.call.side_effect = call
                self.assertFalse(self.ready(device))
                self.assertEqual([c[-1] for c in self.inputs(device)], ['400', 'KEYCODE_BACK'])

    def test_retry_never_sends_swipe_if_reset_cannot_restore_launcher(self):
        device = self.device()
        original = device.call.side_effect
        def call(*args, **kw):
            if args[-1] in ('KEYCODE_HOME', 'KEYCODE_BACK'): return ''
            return original(*args, **kw)
        device.call.side_effect = call
        self.assertFalse(self.ready(device))
        self.assertEqual([c[-1] for c in self.inputs(device)], ['400', 'KEYCODE_BACK', 'KEYCODE_HOME'])

    def test_transition_consumes_only_remaining_budget(self):
        device = self.device()
        self.drop_input = True
        original = device.call.side_effect
        def call(*args, **kw):
            if kw['deadline'] <= self.clock: raise sp.TimeoutExpired(args, 0)
            return original(*args, **kw)
        device.call.side_effect = call
        self.assertFalse(self.ready(device, start=179.5))
        self.assertEqual([c[0] for c in self.inputs(device)], ['swipe'])
        self.assertEqual(self.clock, 180)
        self.assertTrue(all(c.kwargs['deadline'] == 180 for c in device.call.call_args_list))

    def test_palette_churn_and_post_input_relock_fail(self):
        device = self.device()
        device.palette.side_effect = [NEW, ('other.frro', NEW[1])]
        self.assertFalse(self.ready(device))
        device = self.device()
        def relock(**kw):
            self.responses[('getprop', 'sys.user.0.ce_available')] = 'false'
            return NEW
        device.palette.side_effect = relock
        self.assertFalse(self.ready(device))

    def test_reboot_requires_replacement_and_same_final_state(self):
        for state in ('STATE_ENABLED', 'STATE_DISABLED'):
            previous = ('old.frro', state)
            device = self.device(state)
            self.assertTrue(self.ready(device, previous))
            device.palette.return_value = previous
            self.assertFalse(self.ready(device, previous))
            device.palette.return_value = ('new.frro', 'STATE_DISABLED' if state == 'STATE_ENABLED' else 'STATE_ENABLED')
            self.assertFalse(self.ready(device, previous))

    def test_stale_palette_rejected_by_real_predicate_not_only_parser(self):
        device = self.device()
        device.palette = Device.palette.__get__(device)
        original = device.call.side_effect
        def call(*args, **kw):
            if args[1:3] == ('cmd', 'overlay'):
                return 'mBaseCodePath....: /data/old.frro\nmState....: STATE_ENABLED'
            if len(args) == 2 and args[1].startswith('stat '): return '99\nbtime 100'
            return original(*args, **kw)
        device.call.side_effect = call
        self.assertFalse(self.ready(device))
        self.assertFalse(any(c.args[1:2] == ('input',) for c in device.call.call_args_list))

    def test_readiness_180s_timeout_never_returns_success(self):
        device = self.device()
        device.boot_ready = Mock(return_value=False)
        clock = 0
        def sleep(seconds):
            nonlocal clock
            clock += seconds
        with patch('run.time.monotonic', side_effect=lambda: clock), patch('run.time.sleep', side_effect=sleep), patch('run.sp.run', return_value=Mock(returncode=0)):
            with self.assertRaisesRegex(RuntimeError, 'functional input/UI'): device.boot()
        self.assertEqual(clock, 180)
        self.assertTrue(all(c.args == (None, 180) for c in device.boot_ready.call_args_list))

    def test_probe_errors_and_timeouts_fail_closed(self):
        for error in (sp.CalledProcessError(1, 'adb'), sp.TimeoutExpired('adb', 10)):
            device = self.device()
            device.call.side_effect = error
            self.assertFalse(self.ready(device))

    def test_call_caps_each_command_to_remaining_deadline(self):
        device = Device.__new__(Device)
        device.adb = ['unused']
        with patch('run.time.monotonic', return_value=175), patch('run.text') as text:
            device.call('shell', 'probe', deadline=180)
            self.assertEqual(text.call_args.kwargs['timeout'], 5)
        with patch('run.time.monotonic', return_value=0), patch('run.text') as text:
            device.call('shell', 'probe', deadline=180)
            self.assertEqual(text.call_args.kwargs['timeout'], 10)
        with patch('run.time.monotonic', return_value=180), patch('run.text') as text:
            with self.assertRaises(sp.TimeoutExpired): device.call('shell', 'probe', deadline=180)
            text.assert_not_called()

    def test_boot_bounds_barrier_before_readiness_and_root_retry(self):
        device = self.device()
        original = device.call.side_effect
        attempts = 0
        def call(*args, **kw):
            nonlocal attempts
            if args == ('root',): attempts += 1
            if args == ('shell', 'id', '-u'): return '0' if attempts >= 2 else '2000'
            return original(*args, **kw)
        device.call.side_effect = call
        waits = []
        def until(label, seconds, check):
            waits.append((label, seconds))
            for _ in range(4):
                if check(): return
            self.fail('gate never passed: ' + label)
        with patch('run.until', side_effect=until), patch('run.sp.run', return_value=Mock(returncode=0)), patch('run.time.monotonic', return_value=0):
            device.boot()
        self.assertEqual(attempts, 2)
        self.assertEqual([v for _, v in waits], [1200, 180, 600])
        self.assertIn('barrier', waits[2][0])

    def test_failed_barrier_cannot_reach_ui_gate(self):
        device = self.device()
        def until(label, seconds, check):
            if not check(): raise RuntimeError('Timed out: ' + label)
        with patch('run.until', side_effect=until), patch('run.sp.run', return_value=Mock(returncode=1)):
            with self.assertRaisesRegex(RuntimeError, 'barrier'): device.boot()
        device.palette.assert_not_called()


class PaletteTest(unittest.TestCase):
    def test_actual_freshness_parser_and_single_shell_string(self):
        for state in ('STATE_ENABLED', 'STATE_DISABLED'):
            for clocks, valid in [('100\nbtime 100', True), ('101\nbtime 100', True),
                                  ('99\nbtime 100', False), ('', False),
                                  ('stat: Needs 1 argument\nbtime 100', False),
                                  ('100\nbtime invalid', False)]:
                with self.subTest(state=state, clocks=clocks):
                    device = Device.__new__(Device)
                    device.call = Mock(side_effect=[f'mBaseCodePath....: /data/new.frro\nmState....: {state}', clocks])
                    self.assertEqual(device.palette(), ('/data/new.frro', state) if valid else None)
                    self.assertEqual(device.call.call_args.args, ('shell', "stat -c %Y /data/new.frro; grep '^btime ' /proc/stat"))

    def test_missing_malformed_and_unknown_overlay_fail_closed(self):
        for dump in ('', 'mState....: STATE_ENABLED', 'mBaseCodePath....: /data/new.frro',
                     'mBaseCodePath....: /data/new.frro\nmState....: STATE_UNKNOWN'):
            device = Device.__new__(Device)
            device.call = Mock(return_value=dump)
            self.assertIsNone(device.palette())


if __name__ == '__main__':
    unittest.main(argv=[__file__])

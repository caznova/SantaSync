#!/usr/bin/python3
"""Headless source contract between the XCUITests and the app they drive. Starts nothing.

It proves only that the selectors exist and that the popover's Transfers entry is unconditional;
it is not a GUI pass.
"""
from pathlib import Path
import re
import unittest

PACKAGE = Path(__file__).resolve().parent.parent
SOURCES = PACKAGE / "Sources/SsyncMacApp"
TESTS = Path(__file__).resolve().parent
# Selectors the tests look up by accessibility identifier (lowercase kebab-case by convention).
QUERY = re.compile(r'\[\s*"([a-z][a-z0-9]*(?:-[a-z0-9]+)+)"\s*\]|identifier:\s*"([a-z][a-z0-9]*(?:-[a-z0-9]+)+)"')
DECLARED = re.compile(r'\.accessibilityIdentifier\("((?:[^"\\]|\\.)*)"\)')
# SwiftUI exposes a `Window(_:id:)` scene ID as that window's accessibility identifier.
WINDOW_ID = re.compile(r'static let \w+WindowID = "([a-z][a-z0-9]*(?:-[a-z0-9]+)+)"')
INTERPOLATION = re.compile(r"\\\\\\\(.*?\\\)")
DIRECT_CLICK = re.compile(r"\.\s*(?:click|doubleClick|rightClick)\s*\(")
# Every way XCTest synthesizes a pointer event, and every way it starts, stops or activates an app.
POINTER_EVENT = re.compile(r"\.\s*(?:click|doubleClick|rightClick|scroll|hover|press|tap|swipe\w*)\s*\(")
# Every way XCTest synthesizes a keyboard event, which reaches the frontmost process like a click.
KEY_EVENT = re.compile(r"\.\s*(?:typeKey|typeText)\s*\(")
LIFECYCLE = re.compile(r"\.\s*(?:activate|launch|terminate)\s*\(")
SENT = "try dispatch(target) { $0."
KEY_SENT = "try dispatchKey(field, in: app, fixture: fixture) { $0."
KEY_EVENTS = [KEY_SENT + "typeKey(key, modifierFlags: modifiers) }",
              KEY_SENT + "typeText(digit) }",
              KEY_SENT + "typeText(digit) }"]
# Each schedule digit is its own keystroke and its own `dispatchKey`, so ownership is proven again
# between every two digits.
def digit_loop(pair):
    return "        for digit in digits." + pair + " {\n            " + KEY_SENT + "typeText(digit) }\n        }\n"
PROXY_USE = re.compile(r"XCUIApplication\(bundleIdentifier[^)]*\)")


def proxy_uses(text):
    """Every XCTest proxy construction in `text`, in order."""
    return PROXY_USE.findall(text)


def owned_pointer_binding(text):
    """The single computed click point if it is proven owned before use, else None."""
    if text.count("coordinate(withNormalizedOffset") != 1:
        return None
    start = text.find("private func ownedPointer")
    end = text.find("\n    }\n", start)
    if start < 0 or end < 0:
        return None
    body = text[start:end]
    coord = body.find("coordinate(withNormalizedOffset")
    # The point is read once, proven owned, and that same value is what the dispatch is bound to.
    read = body.find("let point = target.screenPoint", coord)
    bind = body.find("try fixture.requirePointer(at: point, app: app, binding: binding)", read)
    kept = body.find("OwnedPointer(target: target, point: point, app: app, fixture: fixture, binding: binding)", bind)
    if not 0 <= coord < read < bind < kept or body.count(".screenPoint") != 1:
        return None
    return body


def pointer_dispatch(text):
    """The body of the single function that sends pointer events, if every event in `text` goes
    through it and it sends only through `FixtureOwnership.dispatchPointer`, bound to the validated
    point; else None."""
    start = text.find("private func dispatch(_ pointer: OwnedPointer, _ send: (XCUICoordinate) -> Void) throws {")
    end = text.find("\n    }\n", start)
    if start < 0 or end < 0 or text.count("func dispatch(") != 1:
        return None
    body = text[start:end]
    events = [line.strip() for line in text.splitlines() if POINTER_EVENT.search(line.split("//")[0])]
    if not events or any(not line.startswith(SENT) or len(POINTER_EVENT.findall(line)) != 1 for line in events):
        return None
    required = ["accepted = FixtureOwnership.pointerResidualIsAccepted(ProcessInfo.processInfo.environment, for: pointer.fixture.scope)",
                "try FixtureOwnership.dispatchPointer(", "at: pointer.point, owned: pointer.fixture.owned, accepted: accepted,",
                "bound: { try pointer.fixture.requireBound(pointer.app, by: pointer.binding) }",
                "resolve: { pointer.target.screenPoint }, windows: FixtureOwnership.onScreenWindows,",
                "send: { send(pointer.target) }, after: { try pointer.fixture.requireLiveUnique() }"]
    positions = [body.find(part) for part in required]
    if min(positions) < 0 or positions != sorted(positions) or body.count("send(") != 1:
        return None
    # `send` is called nowhere else: not before the checks, not outside `dispatchPointer`.
    if text.count("dispatchPointer(") - text.count("Guard.dispatchPointer(") != 2:  # Its definition and this call.
        return None
    return body


def guard_order(text):
    """Whether `FixtureOwnership.dispatchPointer` refuses before it sends: acceptance, binding, the
    unmoved point and the owning PID all precede `send()`, and ownership is proven again after."""
    start = text.find("static func dispatchPointer(")
    end = text.find("\n    }\n", start)
    if start < 0 or end < 0:
        return False
    body = text[start:end]
    steps = ["guard accepted else { throw Violation.pointerDispatchNotAccepted }", "try bound()",
             "let resolved = resolve()",
             "guard resolved == validated else { throw Violation.pointerMoved(validated: validated, resolved: resolved) }",
             "guard let windows = windows() else { throw Violation.processScanFailed }",
             "try requireInputOwner(pointerOwner(at: validated, windows: windows), owned: owned)",
             "send()", "try after()"]
    positions = [body.find(step) for step in steps]
    return min(positions) >= 0 and positions == sorted(positions) and body.count("send()") == 1


def keyboard_dispatch(text):
    """The body of the single function that sends keyboard events, if every such event in `text` goes
    through it and it sends only through `FixtureOwnership.dispatchKeyboard`, under the same scoped
    acceptance as a pointer event; else None."""
    start = text.find("private func dispatchKey(")
    end = text.find("\n    }\n", start)
    if start < 0 or end < 0 or text.count("func dispatchKey(") != 1:
        return None
    body = text[start:end]
    events = [line.strip() for line in text.splitlines() if KEY_EVENT.search(line.split("//")[0])]
    if any(not line.startswith(KEY_SENT) or len(KEY_EVENT.findall(line)) != 1 for line in events):
        return None
    required = ["accepted = FixtureOwnership.pointerResidualIsAccepted(ProcessInfo.processInfo.environment, for: fixture.scope)",
                "try FixtureOwnership.dispatchKeyboard(", "owned: fixture.owned, accepted: accepted,",
                "bound: { try fixture.requireFrontmost(app) },",
                "guard element.exists, element.isHittable, element.isEnabled else { throw FixtureOwnership.Violation.elementNotVisible }",
                "windows: FixtureOwnership.onScreenWindows,",
                "send: { send(element) }, after: { try fixture.requireLiveUnique() }"]
    positions = [body.find(part) for part in required]
    if min(positions) < 0 or positions != sorted(positions) or body.count("send(") != 1:
        return None
    # `send` is called nowhere else: not before the checks, not outside `dispatchKeyboard`.
    if text.count("dispatchKeyboard(") - text.count("Guard.dispatchKeyboard(") != 2:  # Its definition and this call.
        return None
    return body


def schedule_digit_dispatch(text):
    """Whether `replaceScheduleTime` types a schedule value only as single digits, each through its
    own `dispatchKey`: the digits come from `FixtureOwnership.scheduleDigits`, which refuses anything
    but exactly `HH:mm` and yields one ASCII digit per element, before anything is clicked or typed."""
    start = text.find("func replaceScheduleTime(")
    end = text.find("\n    }\n", start)
    split = text.find("static func scheduleDigits(")
    split_end = text.find("\n    }\n", split)
    if min(start, end, split, split_end) < 0 or text.count("func scheduleDigits(") != 1:
        return False
    body, splitter = text[start:end], text[split:split_end]
    derived = body.find("let digits = try FixtureOwnership.scheduleDigits(text)")
    minutes, hours = body.find(digit_loop("minutes")), body.find(digit_loop("hours"))
    if min(derived, minutes, hours) < 0 or not derived < body.find("try clickVisible(") < minutes < hours:
        return False
    if body.count("typeText(") != 2 or body.count("for digit in ") != 2 or "text.prefix" in body or "text.suffix" in body:
        return False
    required = ["let scalars = Array(text.unicodeScalars)",
                'scalar.isASCII && ("0"..."9").contains(scalar)',
                'guard scalars.count == 5, scalars[2] == ":",',
                "[0, 1, 3, 4].allSatisfy({ isDigit(scalars[$0]) }) else { throw Violation.notScheduleTime }",
                "let digit = { (index: Int) in String(scalars[index]) }",
                "return ([digit(3), digit(4)], [digit(0), digit(1)])"]
    positions = [splitter.find(part) for part in required]
    return min(positions) >= 0 and positions == sorted(positions)

def keyboard_guard_order(text):
    """Whether `FixtureOwnership.dispatchKeyboard` refuses before it sends: acceptance, the owned
    process, the typing target and the owning PID all precede `send()`, and ownership is proven again
    after."""
    start = text.find("static func dispatchKeyboard(")
    end = text.find("\n    }\n", start)
    if start < 0 or end < 0:
        return False
    body = text[start:end]
    steps = ["guard accepted else { throw Violation.keyboardDispatchNotAccepted }", "try bound()",
             "try target()",
             "guard let windows = windows() else { throw Violation.processScanFailed }",
             "try requireInputOwner(keyboardOwner(windows: windows), owned: owned)",
             "send()", "try after()"]
    positions = [body.find(step) for step in steps]
    return min(positions) >= 0 and positions == sorted(positions) and body.count("send()") == 1


def scoped_acceptance(text):
    """The body of the one reader of the runner's acceptance, if a value counts as an acceptance only
    as the word, a CDHash and an absolute root path, compared to nothing on its own; else None."""
    start = text.find("static func pointerResidualScope(")
    end = text.find("\n    }\n", start)
    if start < 0 or end < 0:
        return None
    body = text[start:end]
    required = ["guard let value = environment[pointerResidualKey] else { return nil }",
                'split(separator: ":", maxSplits: 2, omittingEmptySubsequences: false)',
                "parts.count == 3, parts[0] == pointerResidualAccepted, isCDHash(parts[1])",
                'parts[2].hasPrefix("/"), !parts[2].hasSuffix("/")',
                "return ResidualScope(root: parts[2], cdhash: parts[1])"]
    positions = [body.find(part) for part in required]
    if min(positions) < 0 or positions != sorted(positions):
        return None
    # The word appears once, as the first of three conditions: never matched on its own or by prefix.
    return body if body.replace("parts[0] == pointerResidualAccepted", "").count("pointerResidualAccepted") == 0 else None


def exact_scope_check(text):
    """Whether an acceptance is taken only for the whole scope, root and CDHash together."""
    start = text.find("static func pointerResidualIsAccepted(")
    end = text.find("\n    }\n", start)
    if start < 0 or end < 0:
        return False
    return [line.strip() for line in text[start:end].splitlines()][-1] == "pointerResidualScope(environment) == scope"


def launch_gate(text):
    """Whether `launchOwnedFixture` asks for an acceptance before anything is verified or read, and
    asks that it name exactly the fixture whose bundle was just verified, before the spawn."""
    launch = text.split("func launchOwnedFixture(", 1)
    if len(launch) != 2:
        return False
    launch = launch[1].split("\n    }\n", 1)[0]
    try:
        unaccepted = launch.index("let acceptance = try FixtureOwnership.requirePointerResidualScope(ProcessInfo.processInfo.environment)")
        scoped = launch.index("try FixtureOwnership.requireResidualScope(acceptance, for: scope)")
        read = [launch.index(part) for part in ("let appURL = contract.appURL", "trustedRecoveryFixture(",
                                                 "requireIsolatedQueueBuild(", "FixtureChild(")]
        verified = max(launch.index("trustedRecoveryFixture("), launch.index("requireIsolatedQueueBuild("))
    except ValueError:
        return False
    return unaccepted < min(read) and verified < scoped < launch.index("FixtureChild(")


def declared_identifiers():
    found = {}
    for path in sorted(SOURCES.glob("*.swift")):
        for n, line in enumerate(path.read_text().splitlines(), 1):
            for literal in DECLARED.findall(line):
                # `schedule-start-\(index)` declares every `schedule-start-<value>`.
                pattern = INTERPOLATION.sub(".+", re.escape(literal))
                found.setdefault(pattern, []).append("%s:%d" % (path.name, n))
            for literal in WINDOW_ID.findall(line):
                found.setdefault(re.escape(literal), []).append("%s:%d" % (path.name, n))
    return found


def enclosing_conditions(lines, index):
    """Swift `if`/`else` headers whose braces still enclose `lines[index]`."""
    stack = []
    for line in lines[:index]:
        code = line.split("//")[0]
        for char in code:
            if char == "{":
                stack.append(code.strip())
            elif char == "}" and stack:
                stack.pop()
    return [header for header in stack if re.match(r"(\}\s*else\b|if\b|guard\b|switch\b|case\b)", header)]


class SelectorContractTests(unittest.TestCase):
    def test_every_queried_identifier_is_declared_by_the_app(self):
        declared = declared_identifiers()
        queried = {}
        for path in sorted(TESTS.glob("*UITests.swift")):
            for n, line in enumerate(path.read_text().splitlines(), 1):
                for groups in QUERY.findall(line):
                    queried.setdefault(next(g for g in groups if g), []).append("%s:%d" % (path.name, n))
        self.assertIn("open-transfers", queried)
        self.assertIn("open-vault-browser", queried)
        for identifier, sites in sorted(queried.items()):
            with self.subTest(identifier=identifier, sites=sites):
                self.assertTrue(any(re.fullmatch(pattern, identifier) for pattern in declared),
                                "no .accessibilityIdentifier in Sources/SsyncMacApp")

    def test_queue_test_does_not_select_the_transfers_entry_by_title(self):
        # A `Transfers` title prefix also matches the File and Window menu items and the toolbar
        # button; the popover entry is addressed by identifier only.
        text = (TESTS / "QueueUITests.swift").read_text()
        self.assertNotRegex(text, r'BEGINSWITH\s*%@",\s*"Transfers"')
        self.assertIn('app.buttons["open-transfers"]', text)

    def test_popover_transfers_entry_does_not_depend_on_session_transfers(self):
        # The persistent queue is `durableJobs`; `transfers` holds only this session's uploads and
        # exports. An entry gated on `transfers` is absent for a vault whose only work is queued.
        lines = (SOURCES / "DashboardView.swift").read_text().splitlines()
        sites = [n for n, line in enumerate(lines) if '.accessibilityIdentifier("open-transfers")' in line]
        self.assertEqual(len(sites), 1)
        button = max(n for n in range(sites[0]) if "ActionButton(transfersTitle" in lines[n])
        self.assertLessEqual(sites[0] - button, 4, "identifier must be attached to the Transfers button")
        self.assertIn("showTransfersWindow(openWindow)", "\n".join(lines[button:sites[0]]))
        conditions = enclosing_conditions(lines, button)
        self.assertEqual(conditions, [], "the Transfers entry must be unconditional")
        self.assertNotIn("if !vm.transfers.isEmpty", "\n".join(lines))

    def test_status_item_is_clicked_only_after_it_is_hittable(self):
        # An obscured status item still exists; XCTest then clicks its nominal centre, which
        # belongs to another application's menu-bar control.
        menu_bar_tests = [p for p in sorted(TESTS.glob("*UITests.swift")) if not p.name.startswith("VisibleWindow")]
        self.assertEqual([p.name for p in menu_bar_tests], ["QueueUITests.swift", "RecoveryUITests.swift"])
        queue, recovery = (p.read_text() for p in menu_bar_tests)
        self.assertIn("status.waitForExistence(timeout: 8), app.statusItems.count == 1", queue)
        self.assertIn("status.waitForExistence(timeout: 10), app.statusItems.count == 1", recovery)
        self.assertIn('try clickMenuBarItem(app.buttons["open-transfers"], in: app, fixture: fixture)', queue)
        self.assertIn('try clickMenuBarItem(app.buttons["open-vault-browser"], in: app, fixture: fixture)', recovery)
        self.assertIn("try FixtureOwnership.launchContract(kind: .queue,", queue)
        self.assertIn("try FixtureOwnership.launchContract(kind: .recovery,", recovery)
        self.assertIn("try exerciseQueue", (TESTS / "VisibleWindowQueueUITests.swift").read_text())
        # Both menu-bar tests start, address and drive the fixture only through the owned launch and
        # input bindings: no XCTest launch, termination or activation, no proxy of their own, and no
        # pointer event of their own.
        for name, text in (("QueueUITests.swift", queue), ("RecoveryUITests.swift", recovery)):
            with self.subTest(source=name):
                self.assertIn("try fixture.requireMenuBar(app)", text)
                self.assertIn("try clickMenuBarItem(status, in: app, fixture: fixture)", text)
                self.assertIn("try requireVisible(window, in: app, fixture: fixture", text)
                self.assertNotRegex(text, POINTER_EVENT)
                self.assertNotRegex(text, LIFECYCLE)
                self.assertEqual(text.count("try launchOwnedFixture(contract)"), 1)
                self.assertIn("let app = fixture.application", text)
                self.assertNotIn("XCUIApplication(", text)
                self.assertNotRegex(text, r"NSWorkspace|NSRunningApplication|Process\(\)|posix_spawn|CGEvent")
                self.assertLess(text.index("try fixture.requireMenuBar(app)"), text.index("try clickMenuBarItem(status"))

    def test_legacy_launch_and_input_negative_controls(self):
        # What the Recovery menu test did before it was bound to the owned fixture.
        for legacy in ("app.launch()", "app.terminate()", "app . activate ( )"):
            with self.subTest(source=legacy):
                self.assertRegex(legacy, LIFECYCLE)
        for legacy in ("status.click()", "inspect.hover()", "window.scroll(byDeltaX: 0, deltaY: -40)",
                       "row.press(forDuration: 1)", "window . swipeUp ( )"):
            with self.subTest(source=legacy):
                self.assertRegex(legacy, POINTER_EVENT)
        for owned in ("try clickMenuBarItem(status, in: app, fixture: fixture)",
                      "try scrollVisible(window, deltaY: -40, in: app, fixture: fixture)",
                      "try launchOwnedFixture(contract)", "addTeardownBlock { @MainActor in try child.stop() }"):
            with self.subTest(source=owned):
                self.assertNotRegex(owned, POINTER_EVENT)
                self.assertNotRegex(owned, LIFECYCLE)

    def test_visible_window_tests_never_operate_the_status_item(self):
        # The fixture-only window entry is a separate path, never a substitute for the menu-bar pass.
        visible = sorted(TESTS.glob("VisibleWindow*.swift"))
        self.assertEqual([p.name for p in visible], ["VisibleWindowQueueUITests.swift",
                                                     "VisibleWindowRecoveryUITests.swift",
                                                     "VisibleWindowSupport.swift"])
        for path in visible:
            text = path.read_text()
            with self.subTest(source=path.name):
                self.assertNotRegex(text, r"status\w*\.(click|rightClick|doubleClick|hover|press)\(")
                self.assertNotRegex(text, r"statusItems[^\n]*\.(click|rightClick|doubleClick|hover|press)\(")
                if path.name != "VisibleWindowSupport.swift":
                    # The support file is the single place allowed to build the owned proxy and the
                    # owned click point (see test_support_binds_the_proxy_and_click_point...);
                    # test files must never construct either.
                    self.assertNotRegex(text, r"XCUIApplication\(bundleIdentifier")
                    self.assertNotRegex(text, r"XCUIScreen|coordinate\(withNormalizedOffset")
                if path.name.endswith("UITests.swift"):
                    self.assertIn("not a pass of the menu-bar path", text)
                    self.assertIn("reopenFixtureBrowser(", text)
                    self.assertNotRegex(text, DIRECT_CLICK,
                                        "every click goes through clickVisible")
                    self.assertNotIn("clickMenuBarItem(", text)

    def test_support_binds_the_proxy_and_click_point_to_the_owned_fixture(self):
        # The shared support may address its XCTest proxy only by the owned, per-preparation bundle
        # identifier, and compute a click point only once, inside `ownedPointer`, where that point is
        # proven to land in the owned PID's window before it is used. Everything else stays banned.
        support = (TESTS / "VisibleWindowSupport.swift").read_text()
        self.assertEqual(proxy_uses(support), ["XCUIApplication(bundleIdentifier: owned.bundleIdentifier)"])
        self.assertNotRegex(support, r"XCUIScreen")
        pointer = owned_pointer_binding(support)
        self.assertIsNotNone(pointer)
        self.assertIn("try requireVisible(element, in: app, fixture: fixture, timeout: timeout, binding: binding)", pointer)
        for method, binding in [("clickVisible", "window"), ("clickMenuBarItem", "menuBar"), ("scrollVisible", "window")]:
            with self.subTest(method=method):
                body = support.split(f"func {method}(", 1)[1].split("\n    }", 1)[0]
                self.assertIn(f"try ownedPointer(on: element, in: app, fixture: fixture, timeout: timeout, binding: .{binding})", body)
        self.assertEqual(support.count("timeout: timeout, binding: .menuBar)"), 1)

    def test_every_pointer_event_is_dispatched_at_the_validated_point_of_the_owned_process(self):
        # No UI test source sends a pointer event except the support's three entry points, each as
        # the closure of `dispatch`, which sends only through `FixtureOwnership.dispatchPointer`: at
        # the point `ownedPointer` validated, to the owned PID, or not at all.
        support = (TESTS / "VisibleWindowSupport.swift").read_text()
        self.assertIsNotNone(pointer_dispatch(support))
        self.assertTrue(guard_order(support))
        self.assertEqual([line.strip() for line in support.splitlines() if POINTER_EVENT.search(line.split("//")[0])],
                         [SENT + "click() }", SENT + "click() }", SENT + "scroll(byDeltaX: 0, deltaY: deltaY) }"])
        self.assertNotRegex(support, LIFECYCLE)
        self.assertNotRegex(support, r"CGEvent(Post|CreateMouseEvent)|CGWarpMouseCursorPosition|AXUIElementPerformAction")
        for path in sorted(TESTS.glob("*.swift")):
            if path.name != "VisibleWindowSupport.swift":
                with self.subTest(source=path.name):
                    self.assertNotRegex(path.read_text(), POINTER_EVENT)
                    self.assertNotRegex(path.read_text(), LIFECYCLE)
        # The acceptance is read from the runner's environment and never placed there by the tests.
        for path in sorted(TESTS.glob("*.swift")):
            self.assertNotRegex(path.read_text(), r"setenv|putenv", path.name)

    def test_nothing_starts_unless_the_acceptance_names_exactly_the_verified_fixture(self):
        # The acceptance is scoped: a value counts only as the word, a CDHash and a root path, and is
        # taken only for both together with the fixture in hand, so one issued for another prepared
        # root or another build does not carry over. The launch asks for it before anything is verified
        # or read, and asks that it name this fixture, by the CDHash just verified, before the spawn.
        support = (TESTS / "VisibleWindowSupport.swift").read_text()
        self.assertIsNotNone(scoped_acceptance(support))
        self.assertTrue(exact_scope_check(support))
        launch = support.split("func launchOwnedFixture(", 1)[1].split("\n    }\n", 1)[0]
        self.assertTrue(launch_gate(support))
        unaccepted = launch.index("let acceptance = try FixtureOwnership.requirePointerResidualScope(ProcessInfo.processInfo.environment)")
        scoped = launch.index("try FixtureOwnership.requireResidualScope(acceptance, for: scope)")
        for read in ("let appURL = contract.appURL", "trustedRecoveryFixture(", "requireIsolatedQueueBuild(", "FixtureChild("):
            self.assertLess(unaccepted, launch.index(read), "nothing is verified, read or started first")
        for verified in ("trustedRecoveryFixture(", "requireIsolatedQueueBuild("):
            self.assertLess(launch.index(verified), scoped, "the scope holds the CDHash the bundle was verified to carry")
        self.assertLess(scoped, launch.index("FixtureChild("), "and is required before anything is spawned")

    def test_every_keystroke_is_dispatched_under_the_scoped_acceptance_to_the_owned_process(self):
        # No UI test source types except the support's `dispatchKey`, which sends only through
        # `FixtureOwnership.dispatchKeyboard`: under the same acceptance as a click, to the owned PID,
        # or not at all.
        support = (TESTS / "VisibleWindowSupport.swift").read_text()
        self.assertIsNotNone(keyboard_dispatch(support))
        self.assertTrue(keyboard_guard_order(support))
        self.assertEqual([line.strip() for line in support.splitlines() if KEY_EVENT.search(line.split("//")[0])],
                         KEY_EVENTS)
        self.assertTrue(schedule_digit_dispatch(support))
        for path in sorted(TESTS.glob("*.swift")):
            if path.name != "VisibleWindowSupport.swift":
                with self.subTest(source=path.name):
                    self.assertNotRegex(path.read_text(), KEY_EVENT)

    def test_scoped_acceptance_and_launch_gate_negative_controls(self):
        support = (TESTS / "VisibleWindowSupport.swift").read_text()
        reader = "parts.count == 3, parts[0] == pointerResidualAccepted, isCDHash(parts[1])"
        for name, broken in [
                ("the bare word alone accepted", support.replace(reader, "parts.count >= 1, parts[0] == pointerResidualAccepted")),
                ("the word accepted by prefix", support.replace(reader, "parts.count == 3, parts[0].hasPrefix(pointerResidualAccepted), isCDHash(parts[1])")),
                ("CDHash not required", support.replace(reader, "parts.count == 3, parts[0] == pointerResidualAccepted, true")),
                ("root not required", support.replace('parts[2].hasPrefix("/")', "true")),
                ("any root suffix tolerated", support.replace('!parts[2].hasSuffix("/")', "true"))]:
            with self.subTest(control=name):
                self.assertNotEqual(broken, support)
                self.assertIsNone(scoped_acceptance(broken))
        whole = "pointerResidualScope(environment) == scope"
        for name, broken in [
                ("an acceptance taken for any fixture", support.replace(whole, "pointerResidualScope(environment) != nil")),
                ("scope compared by CDHash only", support.replace(whole, "pointerResidualScope(environment)?.cdhash == scope.cdhash")),
                ("scope compared by root only", support.replace(whole, "pointerResidualScope(environment)?.root == scope.root"))]:
            with self.subTest(control=name):
                self.assertNotEqual(broken, support)
                self.assertFalse(exact_scope_check(broken))
        asked = "let acceptance = try FixtureOwnership.requirePointerResidualScope(ProcessInfo.processInfo.environment)"
        bound = "try FixtureOwnership.requireResidualScope(acceptance, for: scope)"
        for name, broken in [
                ("launch without asking for an acceptance",
                 support.replace(asked, 'let acceptance = FixtureOwnership.ResidualScope(root: "/", cdhash: String(repeating: "0", count: 40))')),
                ("launch without binding the acceptance to the fixture", support.replace(bound, "_ = acceptance")),
                ("acceptance bound only after the spawn",
                 support.replace("        " + bound + "\n", "").replace(
                     "        let fixture = OwnedFixture(", "        " + bound + "\n        let fixture = OwnedFixture("))]:
            with self.subTest(control=name):
                self.assertNotEqual(broken, support)
                self.assertFalse(launch_gate(broken))

    def test_keyboard_dispatch_contract_negative_controls(self):
        support = (TESTS / "VisibleWindowSupport.swift").read_text()
        for name, broken in [
                ("raw keystroke beside the dispatch", support.replace("        try key(.delete)\n", "        field.typeText(\"x\")\n        try key(.delete)\n")),
                ("acceptance assumed", support.replace("owned: fixture.owned, accepted: accepted,", "owned: fixture.owned, accepted: true,")),
                ("owned process not proven again", support.replace("bound: { try fixture.requireFrontmost(app) },", "bound: {},")),
                ("typing target not proven", support.replace("guard element.exists, element.isHittable, element.isEnabled else { throw FixtureOwnership.Violation.elementNotVisible }", "guard true else { throw FixtureOwnership.Violation.elementNotVisible }")),
                ("no proof after the event", support.replace("send: { send(element) }, after: { try fixture.requireLiveUnique() }", "send: { send(element) }, after: {}")),
                ("event before the checks", support.replace("        try FixtureOwnership.dispatchKeyboard(", "        send(element)\n        try FixtureOwnership.dispatchKeyboard(")),
                ("a second typing path", support + "\nfunc other(_ field: XCUIElement) { field.typeText(\"x\") }\n")]:
            with self.subTest(control=name):
                self.assertNotEqual(broken, support)
                self.assertIsNone(keyboard_dispatch(broken))
        for name, broken in [
                ("send before the owner check", support.replace("        send()\n        try after()\n    }\n\n    /// Whether the status item", "        try after()\n    }\n\n    /// Whether the status item").replace("        try bound()\n        try target()\n", "        send()\n        try bound()\n        try target()\n")),
                ("refusal default removed", support.replace("guard accepted else { throw Violation.keyboardDispatchNotAccepted }", "")),
                ("no proof after the event", support.replace("        send()\n        try after()\n    }\n\n    /// Whether the status item", "        send()\n    }\n\n    /// Whether the status item")),
                ("typing target not asked", support.replace("        try target()\n", ""))]:
            with self.subTest(control=name):
                self.assertNotEqual(broken, support)
                self.assertFalse(keyboard_guard_order(broken))

    def test_schedule_digit_dispatch_negative_controls(self):
        support = (TESTS / "VisibleWindowSupport.swift").read_text()
        loop = digit_loop("minutes")
        for name, broken in [
                ("both minute digits in one dispatch",
                 support.replace(loop, "        " + KEY_SENT + "typeText(digits.minutes.joined()) }\n")),
                ("both hour digits in one dispatch",
                 support.replace(digit_loop("hours"), "        " + KEY_SENT + "typeText(digits.hours.joined()) }\n")),
                ("one dispatch around the whole loop",
                 support.replace(loop, "        try dispatchKey(field, in: app, fixture: fixture) { e in for digit in digits.minutes { e.typeText(digit) } }\n")),
                ("the pair typed from the raw text",
                 support.replace(loop, "        " + KEY_SENT + "typeText(String(text.suffix(2))) }\n")),
                ("digits derived after the first click",
                 support.replace("        let digits = try FixtureOwnership.scheduleDigits(text)\n", "").replace(
                     "        let before = field.value", "        let digits = try FixtureOwnership.scheduleDigits(text)\n        let before = field.value")),
                ("pairs returned instead of digits",
                 support.replace("return ([digit(3), digit(4)], [digit(0), digit(1)])", "return ([digit(3) + digit(4)], [digit(0) + digit(1)])")),
                ("any length accepted", support.replace("guard scalars.count == 5, scalars[2] == \":\",", "guard scalars.count >= 5, scalars[2] == \":\",")),
                ("non-ASCII digits accepted", support.replace('scalar.isASCII && ("0"..."9").contains(scalar)', "scalar.properties.numericType != nil")),
                ("a digit position unchecked", support.replace("[0, 1, 3, 4].allSatisfy", "[0, 3, 4].allSatisfy"))]:
            with self.subTest(control=name):
                self.assertNotEqual(broken, support)
                self.assertFalse(schedule_digit_dispatch(broken))

    def test_pointer_dispatch_contract_negative_controls(self):
        support = (TESTS / "VisibleWindowSupport.swift").read_text()
        for name, broken in [
                ("raw click beside the dispatch", support.replace(SENT + "click() }", "target.target.click()", 1)),
                ("dispatch at a point resolved anew", support.replace("at: pointer.point, owned:", "at: pointer.target.screenPoint, owned:")),
                ("acceptance assumed", support.replace("accepted: accepted,", "accepted: true,")),
                ("binding not proven again", support.replace("bound: { try pointer.fixture.requireBound(pointer.app, by: pointer.binding) }", "bound: {}")),
                ("event before the checks", support.replace("        try FixtureOwnership.dispatchPointer(", "        send(pointer.target)\n        try FixtureOwnership.dispatchPointer(")),
                ("a second dispatch path", support + "\nfunc other() throws { try FixtureOwnership.dispatchPointer() }\n")]:
            with self.subTest(control=name):
                self.assertNotEqual(broken, support)
                self.assertIsNone(pointer_dispatch(broken))
        for name, broken in [
                ("send before the owner check", support.replace("        send()\n        try after()", "        try after()").replace("        try bound()\n", "        send()\n        try bound()\n")),
                ("moved point tolerated", support.replace("guard resolved == validated else {", "guard true else {")),
                ("refusal default removed", support.replace("guard accepted else { throw Violation.pointerDispatchNotAccepted }", "")),
                ("no proof after the event", support.replace("        send()\n        try after()", "        send()"))]:
            with self.subTest(control=name):
                self.assertNotEqual(broken, support)
                self.assertFalse(guard_order(broken))

    def test_window_visibility_waits_for_activation_before_the_frontmost_rule(self):
        # A window the fixture opens makes it frontmost only later: the rule is asked after a bounded
        # wait, never before it, and the wait itself activates and sends nothing.
        support = (TESTS / "VisibleWindowSupport.swift").read_text()
        body = support.split("func requireVisible(", 1)[1].split("\n    }\n", 1)[0]
        wait = body.index("try fixture.awaitBound(app, by: binding, timeout: timeout)")
        self.assertLess(wait, body.index("element.waitForExistence(timeout: timeout)"))
        self.assertLess(wait, body.index("try fixture.requireBound(app, by: binding)"))
        self.assertEqual(body.count("try fixture.requireBound(app, by: binding)"), 2)
        awaited = support.split("static func awaitFrontmost(", 1)[1].split("\n    }\n", 1)[0]
        steps = [awaited.index(step) for step in ("try owned()", "if frontmost() { return }",
                                                  "guard now() < deadline else { throw Violation.notFrontmost }", "pause()")]
        self.assertEqual(steps, sorted(steps))
        bound = support.split("func awaitBound(", 1)[1].split("\n    }\n", 1)[0]
        self.assertIn("FixtureOwnership.awaitFrontmost(", bound)
        self.assertNotRegex(awaited + bound, r"activate|reopen|\.click|typeKey|typeText")

    def test_proxy_and_click_point_contract_negative_controls(self):
        foreign = 'let app = XCUIApplication(bundleIdentifier: "io.acaz.ssync.recovery-ui-fixture")'
        self.assertNotEqual(proxy_uses(foreign), ["XCUIApplication(bundleIdentifier: owned.bundleIdentifier)"])
        self.assertNotRegex(foreign, r"XCUIApplication\(bundleIdentifier: owned\.bundleIdentifier\)")
        unbound = """    private func ownedPointer(on element: XCUIElement, in app: XCUIApplication, fixture: OwnedFixture,
                              timeout: TimeInterval) throws -> XCUICoordinate {
        try requireVisible(element, in: app, fixture: fixture, timeout: timeout)
        let target = element.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))
        return target
    }
"""
        # The reviewed defect: one resolution of the point is validated, another is what gets clicked.
        support = (TESTS / "VisibleWindowSupport.swift").read_text()
        rebound = support.replace("try fixture.requirePointer(at: point, app: app, binding: binding)",
                                  "try fixture.requirePointer(at: target.screenPoint, app: app, binding: binding)")
        self.assertNotEqual(rebound, support)
        self.assertIsNone(owned_pointer_binding(rebound), "the validated point and the dispatched point are one value")
        dropped = support.replace("OwnedPointer(target: target, point: point, app:", "OwnedPointer(target: target, point: target.screenPoint, app:")
        self.assertNotEqual(dropped, support)
        self.assertIsNone(owned_pointer_binding(dropped))
        self.assertIsNone(owned_pointer_binding(unbound), "a click point without the ownership proof is refused")
        doubled = unbound.replace("return target", "_ = element.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))\n        return target")
        self.assertIsNone(owned_pointer_binding(doubled), "exactly one computed click point is allowed")
        self.assertRegex("window.coordinate(withNormalizedOffset: CGVector(dx: 0, dy: 0)).click()", DIRECT_CLICK)

    def test_direct_click_guard_negative_controls(self):
        old = re.compile(r"(?<!clickVisible\()\b\w+\.click\(\)")
        for source in ('app.buttons["open-transfers"].click()',
                       'app.buttons.element(boundBy: 0).click()',
                       'button . doubleClick ()',
                       'app.buttons["open-transfers"] . rightClick ( )'):
            with self.subTest(source=source):
                self.assertNotRegex(source, old)
                self.assertRegex(source, DIRECT_CLICK)
        for source in ('clickVisible(app.buttons["open-transfers"])',
                       'button.waitForExistence(timeout: 1)'):
            with self.subTest(source=source):
                self.assertNotRegex(source, DIRECT_CLICK)


if __name__ == "__main__":
    unittest.main()

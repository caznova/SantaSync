import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

// Phase 3 transfer schedule (CLIENT_API §7.3): the host-side UTC window helpers, their parity
// with Core's validation and admission decision, persistence of the saved windows (including
// fail-closed repair and bounded input), and re-application after lock/unlock.
@Suite("Transfer schedule: UTC policy windows")
struct TransferScheduleTests {

    private func window(_ start: UInt16, _ end: UInt16) -> VaultTimeWindow { VaultTimeWindow(startMinute: start, endMinute: end) }

    // MARK: - Clock text (Settings editor input)

    @Test("UTCClock parsing accepts only bounded H:MM / HH:MM input")
    func clockParsingIsBounded() {
        #expect(VaultTimeWindow.parseClock("00:00") == 0)
        #expect(VaultTimeWindow.parseClock("0:00") == 0)
        #expect(VaultTimeWindow.parseClock("9:05") == 545)
        #expect(VaultTimeWindow.parseClock("23:59") == 1439)
        #expect(VaultTimeWindow.parseClock("24:00") == 1440)
        #expect(VaultTimeWindow.parseClock(" 7:30 ") == 450) // Surrounding whitespace is tolerated.
        for rejected in ["24:01", "25:00", "12:60", "12:5", "1230", "1:2:3", "", "  ", "ab:cd", "+7:30", "-1:00",
                         "07:-30", "７:30", "0:000", "000:00", "7 :30", "07: 30"] {
            #expect(VaultTimeWindow.parseClock(rejected) == nil, "\(rejected)")
        }
    }

    @Test("UTCClock labels round-trip every valid minute and render the end of the day as 24:00")
    func clockLabelsRoundTrip() {
        #expect(VaultTimeWindow.clockLabel(minute: 0) == "00:00")
        #expect(VaultTimeWindow.clockLabel(minute: 545) == "09:05")
        #expect(VaultTimeWindow.clockLabel(minute: 1440) == "24:00")
        for minute in UInt16(0)...1440 { #expect(VaultTimeWindow.parseClock(VaultTimeWindow.clockLabel(minute: minute)) == minute) }
        #expect(window(1380, 1440).startLabel == "23:00"); #expect(window(1380, 1440).endLabel == "24:00")
    }

    @Test("UTC minute of a date follows Core's wall-time derivation")
    func utcMinuteOfDate() {
        #expect(VaultTimeWindow.utcMinute(of: Date(timeIntervalSince1970: 0)) == 0)
        #expect(VaultTimeWindow.utcMinute(of: Date(timeIntervalSince1970: 86_399)) == 1439)
        #expect(VaultTimeWindow.utcMinute(of: Date(timeIntervalSince1970: 86_400)) == 0)
        #expect(VaultTimeWindow.utcMinute(of: Date(timeIntervalSince1970: 90_061)) == 61)
        // Core has no wall-clock minute before the epoch (`duration_since(UNIX_EPOCH)` fails) and
        // blocks scheduled work; the host must not turn that into minute zero.
        #expect(VaultTimeWindow.utcMinute(of: Date(timeIntervalSince1970: -5)) == nil)
        #expect(VaultTimeWindow.utcMinute(of: Date(timeIntervalSince1970: -0.001)) == nil)
        #expect(VaultTimeWindow.utcMinute(of: Date(timeIntervalSince1970: .infinity)) == nil)
        #expect(VaultTimeWindow.utcMinute(of: Date(timeIntervalSince1970: .nan)) == nil)
        let midnight = VaultTransferPolicy(windows: [VaultTimeWindow(startMinute: 0, endMinute: 60)])
        #expect(midnight.scheduleBlock(utcMinute: VaultTimeWindow.utcMinute(of: Date(timeIntervalSince1970: -5))) == .schedule)
        #expect(midnight.scheduleBlock(utcMinute: VaultTimeWindow.utcMinute(of: Date(timeIntervalSince1970: 5))) == nil)
        #expect(VaultTransferPolicy.nextBoundary(after: Date(timeIntervalSince1970: -5), windows: midnight.windows) == Date(timeIntervalSince1970: 1))
    }

    // MARK: - Validation and membership parity with Core `TransferPolicy::validate` / `blocked`

    @Test("Window validity matches the Core contract: start 0...1439, end 0...1440, start != end")
    func windowValidityMatchesCore() {
        for valid in [window(0, 1440), window(1380, 60), window(600, 0), window(1439, 1440), window(0, 1)] {
            #expect(valid.isValid, "\(valid)")
        }
        for invalid in [window(0, 0), window(1440, 1), window(1, 1441), window(1439, 1439), window(1440, 1440)] {
            #expect(!invalid.isValid, "\(invalid)")
        }
        #expect(!VaultTransferPolicy(windows: Array(repeating: window(0, 60), count: VaultTransferPolicy.maxWindows + 1)).isValid)
        #expect(VaultTransferPolicy(windows: Array(repeating: window(0, 60), count: VaultTransferPolicy.maxWindows)).isValid)
        #expect(!VaultTransferPolicy(windows: [window(0, 1), window(5, 5)]).isValid)
    }

    @Test("Half-open membership mirrors Core, including midnight crossing and end == 0")
    func membershipMirrorsCore() {
        let allDay = window(0, 1440)
        for minute in UInt16(0)...1439 { #expect(allDay.contains(minute)) }
        #expect(!allDay.contains(1440))
        #expect(!allDay.crossesMidnight); #expect(allDay.durationMinutes == 1440)

        let overnight = window(1380, 60) // 23:00 – 01:00
        #expect(overnight.crossesMidnight); #expect(overnight.durationMinutes == 120)
        for inside in [UInt16(1380), 1439, 0, 59] { #expect(overnight.contains(inside), "\(inside)") }
        for outside in [UInt16(60), 1379, 720] { #expect(!overnight.contains(outside), "\(outside)") }

        let untilMidnight = window(600, 0) // Core treats end 0 like 1440 for a crossing window.
        #expect(untilMidnight.contains(600)); #expect(untilMidnight.contains(1439))
        #expect(!untilMidnight.contains(0)); #expect(!untilMidnight.contains(599))
        #expect(untilMidnight.durationMinutes == 840)

        let daytime = window(540, 1020)
        #expect(daytime.contains(540)); #expect(daytime.contains(1019))
        #expect(!daytime.contains(539)); #expect(!daytime.contains(1020)); #expect(!daytime.crossesMidnight)
    }

    @Test("The pure admission mirror keeps Core's precedence: pause, network, schedule; missing time fails closed")
    func blockMirrorPrecedence() {
        #expect(VaultTransferPolicy(paused: true, wifiLanOnly: true, windows: [window(0, 1)]).block(network: .offline, utcMinute: 0) == .paused)
        #expect(VaultTransferPolicy(wifiLanOnly: true).block(network: .unknown, utcMinute: 0) == .network)
        #expect(VaultTransferPolicy(wifiLanOnly: true).block(network: .cellular, utcMinute: 0) == .network)
        #expect(VaultTransferPolicy(wifiLanOnly: true).block(network: .wifi, utcMinute: 0) == nil)
        #expect(VaultTransferPolicy(wifiLanOnly: true).block(network: .lan, utcMinute: 0) == nil)
        #expect(VaultTransferPolicy().block(network: .unknown, utcMinute: nil) == nil) // No windows: all day.
        #expect(VaultTransferPolicy(wifiLanOnly: false).block(network: .offline, utcMinute: nil) == .network)
        let scheduled = VaultTransferPolicy(windows: [window(1380, 60)])
        #expect(scheduled.block(network: .unknown, utcMinute: 30) == nil)
        #expect(scheduled.block(network: .unknown, utcMinute: 720) == .schedule)
        #expect(scheduled.block(network: .unknown, utcMinute: nil) == .schedule) // Missing wall time.
        #expect(scheduled.scheduleBlock(utcMinute: 1400) == nil); #expect(scheduled.scheduleBlock(utcMinute: 700) == .schedule)
    }

    // MARK: - Persistence codec

    @Test("The persisted encoding round-trips and rejects any malformed value as a whole")
    func encodingRoundTrips() {
        let windows = [window(0, 360), window(1380, 1440), window(600, 0)]
        #expect(VaultTransferPolicy.encodeWindows(windows) == "0-360,1380-1440,600-0")
        #expect(VaultTransferPolicy.decodeWindows("0-360,1380-1440,600-0") == windows)
        #expect(VaultTransferPolicy.decodeWindows("") == []); #expect(VaultTransferPolicy.decodeWindows("  ") == nil)
        for malformed in ["garbage", "0-360,bad", "0-360,", ",0-360", "0", "0-", "-360", "1440-1", "0-0", "0-1441", "+0-360", " 0-360", "0-360 ", "0 -360", "0-360-1", "0-360,,600-700"] {
            #expect(VaultTransferPolicy.decodeWindows(malformed) == nil, "\(malformed)")
        }
        let tooMany = VaultTransferPolicy.encodeWindows((0...VaultTransferPolicy.maxWindows).map { window(UInt16($0), UInt16($0 + 1)) })
        #expect(tooMany.split(separator: ",").count == VaultTransferPolicy.maxWindows + 1)
        #expect(VaultTransferPolicy.decodeWindows(tooMany) == nil)
        let atLimit = VaultTransferPolicy.encodeWindows((0..<VaultTransferPolicy.maxWindows).map { window(UInt16($0), UInt16($0 + 1)) })
        #expect(VaultTransferPolicy.decodeWindows(atLimit)?.count == VaultTransferPolicy.maxWindows)
    }

    // MARK: - Preferences: persistence across "relaunch", bounded writes, fail-closed repair

    @Test("Saved windows persist in the owned domain, survive a new store instance and reach transferPolicy")
    func preferencesPersistWindows() {
        let settings = TestSettings(), key = AppPreferences.transferPolicyWindowsKey
        #expect(AppPreferences.allowedKeys.contains(key))
        #expect(settings.prefs.transferPolicyWindows.isEmpty)
        let windows = [window(1380, 60), window(0, 360)]
        settings.prefs.transferPolicyWindows = windows
        #expect(settings.defaults.persistentDomain(forName: settings.suite)?[key] as? String == "1380-60,0-360")
        // A fresh store over the same suite (what the next launch reads).
        let relaunched = AppPreferences(defaults: settings.defaults, suiteName: settings.suite)
        #expect(relaunched.transferPolicyWindows == windows)
        settings.prefs.transferPolicyPaused = true
        #expect(relaunched.transferPolicy == VaultTransferPolicy(paused: true, wifiLanOnly: false, windows: windows))
        #expect(settings.prefs.purgeUnexpectedKeys() == 0) // A valid value is not a repair.
        #expect(settings.prefs.transferPolicyWindows == windows)
        settings.prefs.transferPolicyWindows = []
        #expect(settings.prefs.transferPolicyWindows.isEmpty)
        #expect(settings.defaults.persistentDomain(forName: settings.suite)?[key] as? String == "")
    }

    @Test("Invalid or oversized assignments are not stored; the previous schedule stays")
    func preferenceWritesAreBounded() {
        let settings = TestSettings()
        settings.prefs.transferPolicyWindows = [window(0, 360)]
        settings.prefs.transferPolicyWindows = [window(1440, 1)] // Invalid window.
        #expect(settings.prefs.transferPolicyWindows == [window(0, 360)])
        settings.prefs.transferPolicyWindows = Array(repeating: window(0, 60), count: VaultTransferPolicy.maxWindows + 1)
        #expect(settings.prefs.transferPolicyWindows == [window(0, 360)])
        settings.prefs.transferPolicyWindows = [window(0, 1), window(2, 2)] // One bad entry spoils the whole list.
        #expect(settings.prefs.transferPolicyWindows == [window(0, 360)])
        #expect(settings.prefs.transferPolicy.isValid)
    }

    @Test("A corrupted stored schedule fails closed: blocked repair state on read, by the launch audit and across relaunch")
    func corruptedScheduleFailsClosed() {
        let key = AppPreferences.transferPolicyWindowsKey
        for corrupted in ["garbage", "0-360,bad", "1440-1", "0-0", " 0-360", VaultTransferPolicy.encodeWindows(Array(repeating: window(0, 60), count: 33)),
                          7, true, Data([1]), ["0-360"], AppPreferences.transferScheduleCorruptMarker] as [Any] {
            let settings = TestSettings()
            settings.prefs.transferPolicyWindows = [window(0, 360)]
            #expect(!settings.prefs.transferScheduleNeedsRepair)
            settings.defaults.set(corrupted, forKey: key)
            // No partly trusted list, and never "no windows = all day": the policy blocks everything.
            #expect(settings.prefs.transferScheduleNeedsRepair, "\(corrupted)")
            #expect(settings.prefs.transferPolicyWindows.isEmpty)
            #expect(settings.prefs.transferPolicy == VaultTransferPolicy(paused: true, wifiLanOnly: false, windows: []))
            #expect(settings.prefs.transferPolicy.isValid)
            for network in [VaultNetworkClass.wifi, .lan, .unknown, .cellular, .offline] {
                for minute in [UInt16?.none, 0, 720, 1439] {
                    #expect(settings.prefs.transferPolicy.block(network: network, utcMinute: minute) != nil)
                }
            }
            // Reading is not a repair: the stored value is still there, still unreadable.
            #expect(settings.defaults.persistentDomain(forName: settings.suite)?[key] != nil)
            #expect(settings.prefs.transferScheduleNeedsRepair)
            // The launch audit keeps the state (dropping the untrusted bytes), also for the next launch.
            let repairs = settings.prefs.purgeUnexpectedKeys()
            #expect(repairs == ((corrupted as? String) == AppPreferences.transferScheduleCorruptMarker ? 0 : 1))
            #expect(settings.defaults.persistentDomain(forName: settings.suite)?[key] as? String == AppPreferences.transferScheduleCorruptMarker)
            #expect(settings.prefs.purgeUnexpectedKeys() == 0)
            let relaunched = AppPreferences(defaults: settings.defaults, suiteName: settings.suite)
            #expect(relaunched.transferScheduleNeedsRepair); #expect(relaunched.transferPolicy.paused)
            // An invalid replacement does not leave the repair state.
            relaunched.transferPolicyWindows = [window(1440, 1)]
            #expect(relaunched.transferScheduleNeedsRepair)
            // The user's own pause setting is untouched by the repair state.
            #expect(!relaunched.transferPolicyPaused)
        }
        // Only an explicit valid replacement or an explicit clear leaves it.
        let replaced = TestSettings()
        replaced.defaults.set("0-360,bad", forKey: key); #expect(replaced.prefs.purgeUnexpectedKeys() == 1)
        replaced.prefs.transferPolicyWindows = [window(60, 120)]
        #expect(!replaced.prefs.transferScheduleNeedsRepair)
        #expect(replaced.prefs.transferPolicy == VaultTransferPolicy(windows: [window(60, 120)]))
        let cleared = TestSettings()
        cleared.defaults.set(7, forKey: key)
        cleared.prefs.transferPolicyWindows = []
        #expect(!cleared.prefs.transferScheduleNeedsRepair); #expect(cleared.prefs.transferPolicy == .unrestricted)
        #expect(cleared.defaults.persistentDomain(forName: cleared.suite)?[key] as? String == "")
        // Never stored is the documented default, not a repair state.
        let fresh = TestSettings()
        #expect(!fresh.prefs.transferScheduleNeedsRepair); #expect(fresh.prefs.transferPolicy == .unrestricted)
        let valid = TestSettings()
        valid.defaults.set("0-360,1380-1440", forKey: key)
        #expect(valid.prefs.purgeUnexpectedKeys() == 0)
        #expect(valid.prefs.transferPolicyWindows == [window(0, 360), window(1380, 1440)])
    }

    // MARK: - Re-application after unlock (the host re-applies saved policy; Core resets it on lock)

    @Test("Saved windows reach the client on open and again after lock/unlock; edits and removal re-apply")
    @MainActor
    func windowsAreReappliedAfterUnlock() async throws {
        let settings = TestSettings(), client = FakeVaultClient()
        settings.prefs.transferPolicyWindows = [window(1380, 60)]
        let vault = VaultViewModel(client: client, preferences: settings.prefs)
        #expect(await vault.createVault(url: "https://example.test", token: "t", deviceName: "d", password: "p"))
        #expect(try await client.transferPolicyBlock() == .schedule); #expect(vault.policyBlock == .schedule)
        #expect(vault.scheduleRefreshArmed, "a boundary re-read is pending while windows are saved and the session is open")

        // Lock forgets Core's session policy; the persisted windows are re-applied before the session opens.
        vault.lock(); await vault.waitForClose()
        #expect(vault.policyBlock == nil); #expect(!vault.scheduleRefreshArmed)
        #expect(await vault.unlockWithPassword("p"))
        #expect(try await client.transferPolicyBlock() == .schedule); #expect(vault.policyBlock == .schedule)
        #expect(vault.scheduleRefreshArmed)

        var admissions = 0; vault.onAdmissionChanged = { admissions += 1 }
        settings.prefs.transferPolicyWindows = [window(0, 360)]
        await vault.transferPolicyDidChange()
        #expect(vault.policyBlock == .schedule); #expect(admissions == 1)
        settings.prefs.transferPolicyWindows = []
        await vault.transferPolicyDidChange()
        #expect(try await client.transferPolicyBlock() == nil); #expect(vault.policyBlock == nil); #expect(admissions == 2)
        #expect(!vault.scheduleRefreshArmed, "no windows: nothing to re-read")

        // A fresh store instance (relaunch) and a fresh session still get the saved windows.
        settings.prefs.transferPolicyWindows = [window(0, 1440)]
        let relaunched = AppPreferences(defaults: settings.defaults, suiteName: settings.suite)
        #expect(relaunched.transferPolicy.windows == [window(0, 1440)])
        vault.lock(); await vault.waitForClose(); #expect(!vault.scheduleRefreshArmed)
        #expect(await vault.unlockWithPassword("p"))
        #expect(try await client.transferPolicyBlock() == .schedule); #expect(vault.scheduleRefreshArmed)
    }

    // MARK: - Boundary re-read (foreground only; no OS execution guarantee)

    @Test("The next boundary is the first start/end minute after now, today or tomorrow")
    func nextBoundary() {
        let epoch = Date(timeIntervalSince1970: 0)
        #expect(VaultTransferPolicy.nextBoundary(after: epoch.addingTimeInterval(3600), windows: []) == epoch.addingTimeInterval(3600))
        let day = 86_400.0
        func at(minute: UInt16) -> Date { epoch.addingTimeInterval(Double(minute) * 60 + 17) } // :17 past the minute
        let overnight = [window(1380, 60)]
        #expect(VaultTransferPolicy.nextBoundary(after: at(minute: 100), windows: overnight) == epoch.addingTimeInterval(1380 * 60 + 1))
        #expect(VaultTransferPolicy.nextBoundary(after: at(minute: 59), windows: overnight) == epoch.addingTimeInterval(60 * 60 + 1))
        #expect(VaultTransferPolicy.nextBoundary(after: at(minute: 60), windows: overnight) == epoch.addingTimeInterval(1380 * 60 + 1))
        #expect(VaultTransferPolicy.nextBoundary(after: at(minute: 1400), windows: overnight) == epoch.addingTimeInterval(day + 60 * 60 + 1))
        #expect(VaultTransferPolicy.nextBoundary(after: at(minute: 1439), windows: overnight) == epoch.addingTimeInterval(day + 60 * 60 + 1))
        // `end == 0` and `end == 1440` are both the midnight boundary; the later start wins today.
        #expect(VaultTransferPolicy.nextBoundary(after: at(minute: 10), windows: [window(600, 0)]) == epoch.addingTimeInterval(600 * 60 + 1))
        #expect(VaultTransferPolicy.nextBoundary(after: at(minute: 1000), windows: [window(600, 0)]) == epoch.addingTimeInterval(day + 1))
        #expect(VaultTransferPolicy.nextBoundary(after: at(minute: 1000), windows: [window(600, 1440)]) == epoch.addingTimeInterval(day + 1))
        #expect(VaultTransferPolicy.nextBoundary(after: at(minute: 500), windows: [window(0, 1440)]) == epoch.addingTimeInterval(day + 1))
        // Every boundary is strictly after now, within one day, and on a minute start plus the 1 s margin.
        let windows = [window(300, 420), window(1380, 60)]
        for minute in UInt16(0)...1439 {
            let next = VaultTransferPolicy.nextBoundary(after: at(minute: minute), windows: windows)
            let seconds = next.timeIntervalSince(epoch)
            #expect(seconds > Double(minute) * 60 + 17 && seconds <= day + Double(minute) * 60 + 1)
            #expect(Int(seconds) % 60 == 1)
            #expect([300, 420, 1380, 60].contains((Int(seconds) - 1) / 60 % 1440))
        }
    }
}

import SwiftUI
import SsyncIOSCore
import UniformTypeIdentifiers

struct StorageSettingsView: View {
    let container: AppContainer
    @State private var showChangePassword = false
    @State private var showRotateRecoveryKey = false
    @State private var showConnection = false
    @State private var showForget = false
    @State private var showPairing = false
    @State private var revoking: VaultDevice?
    private var vault: VaultViewModel { container.vault }
    @State private var reserve: UInt64
    @State private var upload: UInt64
    @State private var download: UInt64
    @State private var transfersPaused: Bool
    @State private var wifiLanOnly: Bool
    @State private var windows: [VaultTimeWindow]
    @State private var windowStart = ""
    @State private var windowEnd = ""
    @State private var windowInvalid = false
    @State private var scheduleNeedsRepair: Bool
    @State private var biometric: Bool
    @State private var background: Bool
    @State private var timeout: Int
    @State private var stealthMode: Bool
    @State private var aliasDraft: String
    @State private var newHostAlias = ""
    init(container: AppContainer) {
        self.container = container
        let prefs = container.preferences
        _transfersPaused = State(initialValue: prefs.transferPolicyPaused)
        _wifiLanOnly = State(initialValue: prefs.transferPolicyWifiLanOnly)
        _windows = State(initialValue: prefs.transferPolicyWindows)
        _scheduleNeedsRepair = State(initialValue: prefs.transferScheduleNeedsRepair)
        _reserve = State(initialValue: prefs.spaceReserveBytes)
        _upload = State(initialValue: prefs.maxUploadBps); _download = State(initialValue: prefs.maxDownloadBps)
        _biometric = State(initialValue: prefs.biometricEnabled)
        _background = State(initialValue: prefs.lockOnBackground); _timeout = State(initialValue: prefs.autoLockSeconds)
        _stealthMode = State(initialValue: prefs.stealthLockScreen)
        _aliasDraft = State(initialValue: prefs.activeInstanceAlias)
    }
    var body: some View {
        NavigationStack {
            Form {
                security
                hostInstances
                versionHistorySection
                device
                connectedDevices
                serverStats
                if let features = vault.maintenanceFeatures {
                    StorageMaintenance(vault: vault, features: features)
                }
                limits
                schedule
                Section("Server") {
                    Button("Update Connection…") { showConnection = true }
                    Button("Forget Local Vault…", role: .destructive) { showForget = true }.accessibilityIdentifier("settings.reset")
                }
            }.navigationTitle("Settings").modifier(SessionToolbar(container: container))
            .task {
                await container.browser.refreshVersionHistoryLimit()
                await container.browser.refreshStorageStats()
                if !Task.isCancelled { await container.vault.refreshServerStats() }
                if !Task.isCancelled { await vault.refreshDevices() }
            }
            .sheet(isPresented: $showChangePassword) { ChangePasswordSheet(container: container) }
            .sheet(isPresented: $showRotateRecoveryKey) { RotateRecoveryKeySheet(container: container) }
            .sheet(isPresented: $showPairing) { PairDeviceSheet(container: container) }
            .sheet(isPresented: $showConnection) { UpdateConnectionSheet(container: container) }
            .confirmationDialog("Forget Local Vault?", isPresented: $showForget, titleVisibility: .visible) {
                Button("Forget Local Vault", role: .destructive) { Task { await container.forgetActiveHostInstance() } }.accessibilityIdentifier("dialog.reset.confirm")
                Button("Cancel", role: .cancel) {}
            } message: { Text("This removes the encrypted index, cached files, and saved session from this device. The server vault is not deleted.") }
        }
    }
    private var connectedDevices: some View {
        Section("Connected Devices") {
            if let error = vault.devicesError {
                if vault.devices == nil, error == SsyncClientError.notFound.message {
                    Text("devices.unsupported").foregroundStyle(.secondary) // Server without device routes.
                } else { Text(verbatim: VaultMessage.localized(error)).foregroundStyle(.red) }
            }
            ForEach(vault.devices ?? []) { device in
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: device.name)
                        if device.isCurrent { Text("This Device").font(.caption.bold()).foregroundStyle(.tint) }
                        Text(device.isReadOnly ? "Read Only" : "Read & Write").font(.caption).foregroundStyle(.secondary)
                        Text("Last sync: \(device.lastSyncAtMs.map(dateLabel) ?? String(localized: "Never"))")
                            .font(.caption).foregroundStyle(.secondary)
                    }.accessibilityElement(children: .combine)
                    Spacer()
                    if device.canRevoke {
                        Button("Revoke", role: .destructive) { revoking = device }.buttonStyle(.borderless)
                            .disabled(vault.isReadOnlySession)
                            .accessibilityLabel(Text("Revoke \(device.name)")).accessibilityIdentifier("settings.device.revoke")
                    }
                }
            }
            Button("Pair New Device…") { showPairing = true }
                .disabled(vault.isReadOnlySession).accessibilityIdentifier("settings.pairDevice")
        }
        .alert("Revoke this device?", isPresented: Binding(get: { revoking != nil }, set: { if !$0 { revoking = nil } }), presenting: revoking) { device in
            Button("Revoke", role: .destructive) { Task { await vault.revokeDevice(device) } }
            Button("Cancel", role: .cancel) {}
        } message: { device in Text("devices.revoke.message \(device.name)") }
        .onChange(of: vault.lockGeneration) { _, _ in revoking = nil }
    }
    private var serverStats: some View {
        Section("On Server") {
            if let s = container.vault.serverStats {
                if let quota = s.quota {
                    VStack(alignment: .leading, spacing: 4) {
                        ProgressView(value: quota.fraction).tint(quota.fraction >= 1 ? .red : nil).accessibilityHidden(true)
                        Text("\(byteLabel(quota.used)) of \(byteLabel(quota.limit)) used").font(.footnote)
                    }.accessibilityElement(children: .combine).accessibilityIdentifier("settings.quota")
                }
                LabeledContent("Vault bytes", value: byteLabel(s.blobBytes))
                LabeledContent("Blobs", value: s.blobCount.formatted())
                LabeledContent("Log head", value: s.logHead.formatted())
                LabeledContent("Log size", value: byteLabel(s.logBytes))
                LabeledContent("Version", value: s.serverVersion)
                if let free = s.diskFreeBytes { LabeledContent("Disk free", value: byteLabel(free)) }
                if let total = s.diskTotalBytes { LabeledContent("Disk total", value: byteLabel(total)) }
                if s.diskWarning == true { Label("Disk space is low", systemImage: "exclamationmark.triangle").foregroundStyle(.orange) }
                let lastScrub = s.lastScrubMs.map(dateLabel) ?? String(localized: "stats.scrub.never")
                LabeledContent("Last scrub", value: lastScrub)
                    .accessibilityElement(children: .ignore).accessibilityLabel("Last scrub")
                    .accessibilityValue(Text(verbatim: lastScrub)).accessibilityIdentifier("settings.lastScrub")
                if let count = s.scrubCorruptCount {
                    if count > 0 {
                        let warning = LocalizedStringKey("stats.scrub.corrupt \(count.formatted())")
                        Label(warning, systemImage: "exclamationmark.triangle")
                            .foregroundStyle(.orange).accessibilityElement(children: .ignore)
                            .accessibilityLabel(warning).accessibilityIdentifier("settings.scrubWarning")
                    } else { LabeledContent("Corrupt blobs", value: count.formatted()) }
                }
            }
            Button("Refresh") { Task { await container.vault.refreshServerStats() } }
        }
    }
    private var device: some View {
        let s = container.browser.storageStats ?? StorageStats()
        return Section("On This Device") {
            LabeledContent("Last Sync", value: vault.lastSyncAtMs.map(dateLabel) ?? String(localized: "Never"))
                .accessibilityIdentifier("settings.lastSync")
            HStack {
                Text("Total").accessibilityIdentifier("settings.storageStats.files"); Spacer()
                Text(byteLabel(s.totalBytes)).accessibilityIdentifier("settings.storageStats.bytes")
            }
            GeometryReader { geo in
                HStack(spacing: 0) {
                    segment(.blue, s.pinnedBytes, s, geo); segment(.teal, s.cacheBytes, s, geo)
                    segment(.orange, s.thumbBytes, s, geo); segment(.gray, s.indexBytes, s, geo)
                }.frame(maxWidth: .infinity, alignment: .leading).background(.quaternary).clipShape(Capsule())
            }.frame(height: 12).accessibilityHidden(true)
            LabeledContent("Pinned", value: byteLabel(s.pinnedBytes)).accessibilityIdentifier("settings.storageStats.pinned")
            LabeledContent("Cache", value: byteLabel(s.cacheBytes)).accessibilityIdentifier("settings.storageStats.cache")
            LabeledContent("Thumbnails", value: byteLabel(s.thumbBytes))
            LabeledContent("Index", value: byteLabel(s.indexBytes))
            Picker("Space Reserve", selection: $reserve) {
                Text("512 MB").tag(UInt64(512 << 20))
                ForEach([1, 2, 5, 10], id: \.self) { Text("\($0) GB").tag(UInt64($0) << 30) }
                Text("Off").tag(UInt64(0))
            }.onChange(of: reserve) { _, bytes in Task { await container.browser.setSpaceReserve(bytes) } }
            Button("Clear Cache") {
                let gen = container.vault.lockGeneration
                Task {
                    _ = await container.browser.clearCache()
                    if gen == container.vault.lockGeneration { await container.browser.refreshStorageStats() }
                }
            }.accessibilityIdentifier("settings.clearCache")
        }
    }
    private func segment(_ color: Color, _ n: UInt64, _ stats: StorageStats, _ geo: GeometryProxy) -> some View {
        color.frame(width: geo.size.width * CGFloat(n) / CGFloat(max(1, stats.totalBytes)))
    }
    private var limits: some View {
        Section("Transfers") {
            Toggle("Pause Transfers", isOn: $transfersPaused)
                .accessibilityIdentifier("settings.transfersPaused")
                .onChange(of: transfersPaused) { _, value in
                    container.preferences.transferPolicyPaused = value
                    Task { await vault.transferPolicyDidChange() }
                }
            Toggle("Wi-Fi or LAN Only Transfers", isOn: $wifiLanOnly)
                .accessibilityIdentifier("settings.wifiLanOnly")
                .onChange(of: wifiLanOnly) { _, value in
                    container.preferences.transferPolicyWifiLanOnly = value
                    Task { await vault.transferPolicyDidChange() }
                }
            if let block = vault.policyBlock { Text(VaultMessage.localized(block.message)).foregroundStyle(.secondary) }
            ratePicker("Upload limit", $upload); ratePicker("Download limit", $download)
            Toggle("Wi-Fi Only Pins", isOn: Binding(get: { container.browser.wifiOnlyPins }, set: container.browser.setWifiOnlyPins))
        }.onChange(of: upload) { _, value in container.preferences.maxUploadBps = value; Task { await container.vault.applyTransferLimits() } }
        .onChange(of: download) { _, value in container.preferences.maxDownloadBps = value; Task { await container.vault.applyTransferLimits() } }
    }
    private func ratePicker(_ title: LocalizedStringKey, _ selection: Binding<UInt64>) -> some View {
        Picker(title, selection: selection) {
            Text("Unlimited").tag(UInt64(0))
            ForEach([5, 10, 25, 50], id: \.self) { Text("\($0) MB/s").tag(UInt64($0) * 1_000_000) }
        }
    }
    // MARK: Phase 3 transfer schedule (CLIENT_API §7.3)

    /// Daily **UTC** windows, edited as text and validated before anything is stored. The fields
    /// and notes say UTC explicitly: the device calendar, time zone and DST are never consulted,
    /// and the windows are the same on every device. A window only makes transfers *eligible*;
    /// iOS decides when the app runs, which the execution note states plainly.
    private var schedule: some View {
        Section("settings.schedule.title") {
            Text("settings.schedule.note").font(.footnote).foregroundStyle(.secondary)
            if scheduleNeedsRepair {
                // Fail closed: the stored schedule could not be read, so nothing transfers until
                // the user adds a window below or explicitly chooses "no schedule".
                Text("settings.schedule.corrupt").font(.footnote).foregroundStyle(.red)
                    .accessibilityIdentifier("settings.schedule.corrupt")
                Button("settings.schedule.clear", role: .destructive) { saveWindows([]) }
                    .accessibilityIdentifier("settings.schedule.clear")
            }
            // `.everyMinute` ticks on the minute, so the status changes at the UTC boundary itself.
            TimelineView(.everyMinute) { context in
                let now = context.date, minute = VaultTimeWindow.utcMinute(of: now)
                Text("settings.schedule.now \(minute.map(VaultTimeWindow.clockLabel(minute:)) ?? "--:--") \(now.formatted(date: .omitted, time: .shortened))")
                    .font(.footnote).foregroundStyle(.secondary).accessibilityIdentifier("settings.schedule.now")
                Text(scheduleStatus(utcMinute: minute)).font(.footnote).accessibilityIdentifier("settings.schedule.status")
            }
            ForEach(Array(windows.enumerated()), id: \.offset) { index, window in
                HStack {
                    Text("settings.schedule.window \(window.startLabel) \(window.endLabel)")
                        .accessibilityIdentifier("settings.schedule.window.\(index)")
                    Spacer()
                    Button("settings.schedule.remove") { removeWindow(at: index) }
                        .accessibilityLabel(Text("settings.schedule.remove.label \(window.startLabel) \(window.endLabel)"))
                        .accessibilityIdentifier("settings.schedule.remove.\(index)")
                }
            }
            HStack(alignment: .top, spacing: 12) {
                clockField("settings.schedule.start", text: $windowStart, identifier: "settings.schedule.start")
                clockField("settings.schedule.end", text: $windowEnd, identifier: "settings.schedule.end")
            }
            Text("settings.schedule.hint").font(.footnote).foregroundStyle(.secondary).accessibilityIdentifier("settings.schedule.hint")
            Button("settings.schedule.add") { addWindow() }
                .disabled(windowStart.isEmpty || windowEnd.isEmpty || windows.count >= VaultTransferPolicy.maxWindows)
                .accessibilityIdentifier("settings.schedule.add")
            if windowInvalid {
                Text("settings.schedule.invalid").font(.footnote).foregroundStyle(.red).accessibilityIdentifier("settings.schedule.invalid")
            }
            if windows.count >= VaultTransferPolicy.maxWindows {
                Text("settings.schedule.limit").font(.footnote).foregroundStyle(.secondary)
            }
            Text("settings.schedule.execution").font(.footnote).foregroundStyle(.secondary)
                .accessibilityIdentifier("settings.schedule.execution")
        }
    }

    /// A clock field whose caption stays visible after text is entered (a placeholder alone
    /// disappears). VoiceOver reads the caption as the field's label, once.
    private func clockField(_ title: LocalizedStringKey, text: Binding<String>, identifier: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title).font(.caption).foregroundStyle(.secondary).accessibilityHidden(true)
                .accessibilityIdentifier(identifier + ".caption")
            TextField("settings.schedule.placeholder", text: text)
                .keyboardType(.numbersAndPunctuation).textInputAutocapitalization(.never).autocorrectionDisabled()
                .submitLabel(.done).accessibilityLabel(Text(title)).accessibilityIdentifier(identifier)
                .onChange(of: text.wrappedValue) { _, _ in windowInvalid = false }
        }
    }

    private func scheduleStatus(utcMinute: UInt16?) -> LocalizedStringKey {
        if container.preferences.transferScheduleNeedsRepair { return "settings.schedule.status.repair" }
        let schedule = VaultTransferPolicy(windows: container.preferences.transferPolicyWindows)
        guard !schedule.windows.isEmpty else { return "settings.schedule.status.allDay" }
        // A missing wall-clock minute blocks scheduled work, as it does in Core.
        return schedule.scheduleBlock(utcMinute: utcMinute) == .schedule
            ? "settings.schedule.status.waiting" : "settings.schedule.status.eligible"
    }

    /// The validation message appears below the fields; VoiceOver users are told as well.
    private func rejectWindow() {
        windowInvalid = true
        AccessibilityNotification.Announcement(String(localized: "settings.schedule.invalid")).post()
    }

    /// Bounded input: both clocks must parse as UTC `HH:MM` and form a valid window. An exact
    /// duplicate of a listed window adds nothing (no error, like Android). The preference write
    /// is the single source of truth; the list only shows the stored, validated value.
    private func addWindow() {
        guard let start = VaultTimeWindow.parseClock(windowStart), let end = VaultTimeWindow.parseClock(windowEnd) else {
            rejectWindow(); return
        }
        let window = VaultTimeWindow(startMinute: start, endMinute: end)
        guard window.isValid else { rejectWindow(); return }
        windowStart = ""; windowEnd = ""; windowInvalid = false
        guard !windows.contains(window), windows.count < VaultTransferPolicy.maxWindows else { return }
        saveWindows(windows + [window])
    }

    private func removeWindow(at index: Int) {
        guard windows.indices.contains(index) else { return }
        saveWindows(windows.enumerated().filter { $0.offset != index }.map(\.element))
    }

    private func saveWindows(_ updated: [VaultTimeWindow]) {
        container.preferences.transferPolicyWindows = updated
        windows = container.preferences.transferPolicyWindows // Read back: only the stored, validated value is shown.
        scheduleNeedsRepair = container.preferences.transferScheduleNeedsRepair
        Task { await vault.transferPolicyDidChange() }
    }
    private var security: some View {
        Section("Vault Security") {
            Toggle("Remember with Face ID", isOn: $biometric).onChange(of: biometric) { _, enabled in
                container.rememberSession(enabled)
            }
            Toggle("Lock on Background", isOn: $background).onChange(of: background) { _, enabled in
                container.preferences.lockOnBackground = enabled; container.autoLock.lockOnBackground = enabled
            }
            Picker("Auto-Lock", selection: $timeout) {
                ForEach([5, 15, 30, 60], id: \.self) { Text("\($0) minutes").tag($0 * 60) }
                Text("Off").tag(0)
            }.accessibilityIdentifier("settings.autoLock").onChange(of: timeout) { _, seconds in
                container.preferences.autoLockSeconds = seconds; container.autoLock.idleTimeout = IdleTimeout(secondsFromPreferences: seconds)
            }
            Button("Change Vault Password…") { showChangePassword = true }
                .disabled(vault.isReadOnlySession).accessibilityIdentifier("settings.changePassword")
            Button("Rotate Recovery Key…") { showRotateRecoveryKey = true }
                .disabled(vault.isReadOnlySession).accessibilityIdentifier("settings.rotateRecoveryKey")
            Button("Lock Now") { container.vault.lock() }
            Button("Lock & Require Password") { container.vault.lockAndRequirePassword() }
        }
    }
    private var hostInstances: some View {
        Section {
            Toggle("Stealth Lock Screen", isOn: $stealthMode)
                .onChange(of: stealthMode) { _, enabled in
                    container.preferences.stealthLockScreen = enabled
                }
            HStack {
                TextField("Active vault alias", text: $aliasDraft)
                    .textInputAutocapitalization(.words)
                    .autocorrectionDisabled()
                Button("Rename") {
                    container.preferences.renameHostInstance(id: container.instanceID, alias: aliasDraft)
                    aliasDraft = container.preferences.activeInstanceAlias
                }
                .disabled(aliasDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
            ForEach(container.preferences.vaultInstances) { slot in
                HStack {
                    Label(slot.alias, systemImage: slot.id == container.instanceID ? "checkmark.circle.fill" : "server.rack")
                    Spacer()
                    if slot.id == container.instanceID {
                        Text("Active").font(.caption).foregroundStyle(.secondary)
                    } else {
                        Button("Switch") {
                            Task { await container.switchToInstance(slot.id) }
                        }
                    }
                }
            }
            HStack {
                TextField("New host label (optional)", text: $newHostAlias)
                    .textInputAutocapitalization(.words)
                    .autocorrectionDisabled()
                Button("Add Host…") {
                    let label = newHostAlias
                    newHostAlias = ""
                    Task { await container.beginAddHostInstance(alias: label) }
                }
                .disabled(container.vault.isBusy || container.preferences.vaultInstances.count >= VaultInstanceSlot.maxSlots)
            }
        } header: {
            Text("Host Instances")
        } footer: {
            Text("When Stealth Lock Screen is enabled, the host selector is hidden while locked and entering a vault's password automatically connects to its matching host while keeping each host's cache and offline files isolated.")
        }
    }

    private var versionHistorySection: some View {
        Section {
            Stepper(
                value: Binding(
                    get: { Int(container.browser.versionHistoryLimit) },
                    set: { next in
                        let clamped = UInt32(min(max(next, Int(VersionHistoryLimits.minVersions)), Int(VersionHistoryLimits.maxVersions)))
                        Task { _ = await container.browser.setVersionHistoryLimit(clamped) }
                    }
                ),
                in: Int(VersionHistoryLimits.minVersions)...Int(VersionHistoryLimits.maxVersions)
            ) {
                LabeledContent("Max versions shown", value: "\(container.browser.versionHistoryLimit)")
            }
            .accessibilityIdentifier("settings.versionLimit")

            if container.browser.versionHistoryLimit != VersionHistoryLimits.defaultMaxVersions {
                Button("Reset Version Limit to Default (5)") {
                    Task { _ = await container.browser.setVersionHistoryLimit(VersionHistoryLimits.defaultMaxVersions) }
                }
                .accessibilityIdentifier("settings.versionLimit.reset")
            }
        } header: {
            Text("Version History & Trash")
        } footer: {
            Text("Caps how many past versions are shown per file or folder (including items emptied from Trash). Default is 5.")
        }
    }
}

private struct StorageMaintenance: View {
    let vault: VaultViewModel
    let features: VaultStorageFeatures
    @Environment(\.scenePhase) private var scenePhase
    @State private var trustBusy = false
    @State private var sealing = false
    @State private var showDeclare = false
    @State private var gcConsent: VaultGcLivePreview?
    @State private var showSweep = false
    @State private var sweepConsent: VaultManagedSweepManifest?
    @State private var showRetry = false
    @State private var retryConsent: VaultManagedSweepPending?

    private var writesDisabled: Bool { vault.isReadOnlySession || vault.isOffline }
    private var canDeclare: Bool { !writesDisabled && !vault.gcBusy && vault.maintenanceFeatures?.gc != nil }
    private var canSweep: Bool { !writesDisabled && !vault.isSweeping && !sealing && vault.maintenanceFeatures != nil }
    private var showManaged: Bool {
        features.gc == .sweep || !vault.managedPending.isEmpty || vault.managedPreview != nil || vault.sweepOutcome != nil
    }

    var body: some View {
        if features.checkpoint || features.gc != nil || showManaged {
            Section("maintenance.title") {
                if let error = vault.maintenanceError {
                    BannerView(text: error, style: .error, onDismiss: vault.clearMaintenanceError)
                }
                if features.checkpoint { checkpoint }
                if let gc = features.gc { gcRows(gc) }
                if showManaged { managed }
            }
            .onChange(of: scenePhase) { _, phase in if phase == .background { dismissConsent() } }
            .onChange(of: vault.gcPreview) { _, _ in showDeclare = false; gcConsent = nil }
            .onChange(of: vault.managedPreview) { _, _ in showSweep = false; sweepConsent = nil }
            .onChange(of: vault.managedPending) { _, pending in
                if let consent = retryConsent, !pending.contains(consent) { showRetry = false; retryConsent = nil }
            }
        }
    }

    private func dismissConsent() {
        showDeclare = false; gcConsent = nil
        showSweep = false; sweepConsent = nil
        showRetry = false; retryConsent = nil
    }

    private var checkpoint: some View {
        Group {
            heading("maintenance.checkpoint.title", icon: "lock.doc")
            Toggle("maintenance.checkpoint.trust", isOn: Binding(get: { vault.checkpointTrust }, set: { allow in
                guard !trustBusy else { return }
                trustBusy = true
                Task {
                    defer { trustBusy = false }
                    await vault.setSessionCheckpointTrust(allow)
                }
            })).disabled(trustBusy).accessibilityIdentifier("maintenance.checkpoint.trust")
            note("maintenance.checkpoint.trustNote")
            Button("maintenance.checkpoint.publish") {
                Task {
                    guard !writesDisabled, vault.maintenanceFeatures?.checkpoint == true else { return }
                    await vault.publishCheckpoint()
                }
            }.disabled(vault.checkpointBusy || writesDisabled).accessibilityIdentifier("maintenance.checkpoint.publish")
            if vault.checkpointBusy { ProgressView() }
            if let outcome = vault.checkpointOutcome {
                Text(checkpointMessage(outcome)).accessibilityIdentifier("maintenance.checkpoint.outcome")
            }
        }
    }

    private func checkpointMessage(_ outcome: VaultPublishOutcome) -> LocalizedStringKey {
        switch outcome {
        case .unsupported: "maintenance.checkpoint.unsupported"
        case .empty: "maintenance.checkpoint.empty"
        case .notCurrent: "maintenance.checkpoint.notCurrent"
        case .unverified: "maintenance.checkpoint.unverified"
        case .diverged: "maintenance.checkpoint.diverged"
        case .tooLarge: "maintenance.checkpoint.tooLarge"
        case .published(let seq, _): "maintenance.checkpoint.published \(seq.formatted())"
        case .superseded(let seq): "maintenance.checkpoint.superseded \(seq.formatted())"
        case .unresolved: "maintenance.checkpoint.unresolved"
        }
    }

    private func gcRows(_ mode: VaultGcMode) -> some View {
        Group {
            heading("maintenance.gc.title", icon: "list.bullet.clipboard")
            note("maintenance.gc.planOnly")
            if mode == .sweep { note("maintenance.gc.noV1Sweep") }
            Button("maintenance.gc.preview") { Task { await vault.loadGcLivePreview() } }
                .disabled(vault.gcBusy || vault.isOffline).accessibilityIdentifier("maintenance.gc.preview")
            if vault.gcBusy { ProgressView() }
            if let preview = vault.gcPreview {
                LabeledContent("maintenance.gc.live", value: preview.liveIds.formatted()).accessibilityIdentifier("maintenance.gc.live")
                LabeledContent("maintenance.gc.cursor", value: preview.cursor.formatted())
            }
            Button("maintenance.gc.declare") {
                gcConsent = vault.gcPreview; showDeclare = gcConsent != nil
            }.disabled(!canDeclare || vault.gcPreview == nil).accessibilityIdentifier("maintenance.gc.declare")
                .alert("maintenance.gc.confirm.title", isPresented: $showDeclare, presenting: gcConsent) { preview in
                    Button("maintenance.gc.confirm.action") {
                        gcConsent = nil
                        let generation = vault.lockGeneration
                        Task {
                            guard scenePhase == .active, generation == vault.lockGeneration,
                                  canDeclare, vault.gcPreview == preview else { return }
                            await vault.declareGcPlan()
                        }
                    }
                    Button("Cancel", role: .cancel) { gcConsent = nil }
                } message: { preview in
                    Text("maintenance.gc.confirm.message \(preview.liveIds.formatted())")
                }
            if let inspection = vault.gcInspection { gcReport(inspection) }
        }
    }

    @ViewBuilder private func gcReport(_ inspection: VaultGcInspection) -> some View {
        switch inspection {
        case .unsupported: Text("maintenance.gc.unsupported")
        case .notCurrent: Text("maintenance.gc.notCurrent")
        case .done(let report):
            DisclosureGroup("maintenance.gc.report") {
                identifier("maintenance.gc.plan", report.plan)
                wireValue("maintenance.state", report.state)
                LabeledContent("Log head", value: report.head.formatted())
                LabeledContent("maintenance.gc.declared", value: report.declaredIds.formatted())
                LabeledContent("maintenance.gc.pages", value: report.pages.formatted())
                identifier("maintenance.gc.digest", report.digest)
                LabeledContent("maintenance.gc.candidates", value: report.candidateCount.formatted())
                LabeledContent("maintenance.gc.candidateBytes", value: byteLabel(report.candidateBytes))
                LabeledContent("maintenance.gc.truncated") { yesNo(report.candidatesTruncated) }
                LabeledContent("maintenance.gc.marked", value: report.status.markedIds.formatted())
                LabeledContent("maintenance.gc.sweepable") { yesNo(report.status.sweepable) }
                if let reason = report.status.reason { wireValue("maintenance.gc.reason", reason) }
                if let date = report.status.notBefore { LabeledContent("maintenance.gc.notBefore", value: secondsDate(date)) }
                if let date = report.status.expiresAt { LabeledContent("maintenance.gc.expiresAt", value: secondsDate(date)) }
                if let digest = report.status.manifestDigest { identifier("maintenance.gc.manifestDigest", digest) }
                if !report.candidates.isEmpty {
                    DisclosureGroup("maintenance.gc.sample") {
                        ForEach(report.candidates.indices, id: \.self) { index in
                            let candidate = report.candidates[index]
                            identifier("maintenance.gc.blobID", candidate.id)
                            LabeledContent("Size", value: byteLabel(candidate.bytes))
                        }
                    }
                }
            }.accessibilityIdentifier("maintenance.gc.report")
        }
    }

    private var managed: some View {
        Group {
            heading("maintenance.sweep.title", icon: "archivebox")
            note("maintenance.sweep.lookOnly")
            Button("maintenance.sweep.preview") {
                guard !sealing else { return }
                sealing = true
                Task {
                    defer { sealing = false }
                    await vault.previewManagedSweep()
                }
            }.disabled(sealing || vault.isSweeping || vault.isOffline).accessibilityIdentifier("maintenance.sweep.preview")
            if sealing { ProgressView() }
            if vault.managedUnsupported { Text("maintenance.sweep.unsupported") }
            if let sealed = vault.managedPreview { sealedRows(sealed) }
            if vault.isSweeping { ProgressView("maintenance.sweep.running") }
            if let outcome = vault.sweepOutcome {
                Text(sweepMessage(outcome)).accessibilityIdentifier("maintenance.sweep.outcome")
            }
            if !vault.managedPending.isEmpty {
                heading("maintenance.sweep.pending", icon: "clock.arrow.circlepath")
                note("maintenance.sweep.cancelNote")
                ForEach(vault.managedPending) { pending in
                    identifier("maintenance.sweep.manifest", pending.manifest)
                    identifier("maintenance.sweep.request", pending.requestId)
                    LabeledContent("maintenance.sweep.created", value: secondsDate(pending.createdS))
                    Button("maintenance.sweep.retry", role: .destructive) {
                        retryConsent = pending; showRetry = true
                    }.disabled(!canSweep).accessibilityIdentifier("maintenance.sweep.retry")
                        // The heading can be offscreen/unmounted in a lazy Form (especially
                        // with multiline Thai labels). Present from the tapped row, with a
                        // per-consent binding so other pending rows cannot present its alert.
                        .alert("maintenance.sweep.retry.title", isPresented: Binding(
                            get: { showRetry && retryConsent == pending },
                            set: { if retryConsent == pending { showRetry = $0 } }
                        ), presenting: retryConsent) { consent in
                            Button("maintenance.sweep.confirm.action", role: .destructive) {
                                retryConsent = nil
                                let generation = vault.lockGeneration
                                Task {
                                    guard scenePhase == .active, generation == vault.lockGeneration, canSweep,
                                          vault.managedPending.contains(consent) else { return }
                                    // Same manifest: the journal reuses its saved request identity.
                                    await vault.confirmManagedSweep(manifest: consent.manifest)
                                }
                            }
                            Button("Cancel", role: .cancel) { retryConsent = nil }
                        } message: { _ in
                            Text("maintenance.sweep.retry.message")
                        }
                    Button("maintenance.sweep.cancel") {
                        Task { await vault.cancelManagedSweep(manifest: pending.manifest) }
                    }.disabled(vault.isSweeping).accessibilityIdentifier("maintenance.sweep.cancel")
                }
            }
        }
    }

    private func sealedRows(_ sealed: VaultManagedSweepManifest) -> some View {
        Group {
            identifier("maintenance.sweep.manifest", sealed.manifest)
            LabeledContent("maintenance.sweep.sealedAt", value: secondsDate(sealed.sealedAt))
            LabeledContent("maintenance.sweep.entries", value: sealed.entries.count.formatted())
            LabeledContent("maintenance.sweep.declaredBytes", value: byteLabel(sealed.totalDeclaredBytes))
            if sealed.entries.isEmpty { note("maintenance.sweep.empty") }
            else {
                DisclosureGroup("maintenance.sweep.entryDetails") {
                    ForEach(sealed.entries.indices, id: \.self) { index in
                        let entry = sealed.entries[index]
                        identifier("maintenance.gc.blobID", entry.id)
                        wireValue("maintenance.state", entry.state)
                        LabeledContent("maintenance.sweep.generation", value: entry.generation.formatted())
                        LabeledContent("maintenance.sweep.declaredBytes", value: byteLabel(entry.length))
                    }
                }
            }
            Button("maintenance.sweep.confirm", role: .destructive) {
                sweepConsent = sealed; showSweep = true
            }.disabled(!canSweep || sealed.entries.isEmpty).accessibilityIdentifier("maintenance.sweep.confirm")
                .alert("maintenance.sweep.confirm.title", isPresented: $showSweep, presenting: sweepConsent) { consent in
                    Button("maintenance.sweep.confirm.action", role: .destructive) {
                        sweepConsent = nil
                        let generation = vault.lockGeneration
                        Task {
                            guard scenePhase == .active, generation == vault.lockGeneration,
                                  canSweep, vault.managedPreview == consent, !consent.entries.isEmpty else { return }
                            await vault.confirmManagedSweep(manifest: consent.manifest)
                        }
                    }
                    Button("Cancel", role: .cancel) { sweepConsent = nil }
                } message: { consent in
                    Text("maintenance.sweep.confirm.message \(consent.entries.count.formatted()) \(byteLabel(consent.totalDeclaredBytes))")
                }
        }
    }

    private func sweepMessage(_ outcome: VaultManagedSweepOutcome) -> LocalizedStringKey {
        switch outcome {
        case .unsupported: "maintenance.sweep.unsupported"
        case .absent: "maintenance.sweep.absent"
        case .retired: "maintenance.sweep.retired"
        case .gracePending: "maintenance.sweep.gracePending"
        case .executed: "maintenance.sweep.executed"
        case .done(let receipt): "maintenance.sweep.done \(receipt.entries.count.formatted()) \(byteLabel(receipt.reclaimedDeclaredBytes))"
        }
    }

    private func heading(_ title: LocalizedStringKey, icon: String) -> some View { Label(title, systemImage: icon).font(.headline) }
    private func note(_ key: LocalizedStringKey) -> some View { Text(key).font(.footnote).foregroundStyle(.secondary) }
    private func yesNo(_ value: Bool) -> Text { value ? Text("maintenance.yes") : Text("maintenance.no") }
    private func secondsDate(_ time: some BinaryInteger) -> String { Date(timeIntervalSince1970: Double(time)).formatted() }

    private func identifier(_ title: LocalizedStringKey, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title)
            Text(verbatim: value).font(.caption.monospaced()).foregroundStyle(.secondary).textSelection(.enabled)
        }
    }

    // Unknown protocol values remain visible as data, never as localization keys.
    private func wireValue(_ title: LocalizedStringKey, _ value: String) -> some View {
        LabeledContent(title) {
            switch value {
            case "collecting": Text("maintenance.state.collecting")
            case "report": Text("maintenance.state.report")
            case "reserved": Text("maintenance.state.reserved")
            case "staged": Text("maintenance.state.staged")
            case "admitted": Text("maintenance.state.admitted")
            case "released": Text("maintenance.state.released")
            case "legacy_v1": Text("maintenance.gc.reason.legacyV1")
            default: Text(verbatim: value)
            }
        }
    }
}

struct ChangePasswordSheet: View {
    let container: AppContainer
    @Environment(\.dismiss) private var dismiss
    @State private var recovery = false
    @State private var current = ""
    @State private var newPassword = ""
    @State private var confirm = ""
    @State private var submission: Task<Void, Never>?
    @Environment(\.scenePhase) private var scenePhase
    private enum Field { case current, new, confirm }
    @FocusState private var focus: Field?
    var body: some View {
        NavigationStack {
            Form {
                Picker("Authenticate with", selection: $recovery) {
                    Text("Current Password").tag(false); Text("Recovery Key").tag(true)
                }.pickerStyle(.segmented).onChange(of: recovery) { _, _ in retireSubmission() }
                SecureField(recovery ? "Recovery Key" : "Current Password", text: $current).focused($focus, equals: .current)
                    .textInputAutocapitalization(.never).autocorrectionDisabled().textContentType(.password).accessibilityIdentifier("pw.current")
                SecureField("New password", text: $newPassword).focused($focus, equals: .new).textContentType(.newPassword).textInputAutocapitalization(.never).autocorrectionDisabled().accessibilityIdentifier("pw.new")
                SecureField("Repeat new password", text: $confirm).focused($focus, equals: .confirm).textContentType(.newPassword).textInputAutocapitalization(.never).autocorrectionDisabled().accessibilityIdentifier("pw.confirm")
                Button("Change Password") { submit() }
                    .disabled(current.isEmpty || newPassword.isEmpty || newPassword != confirm || container.vault.isBusy || container.vault.isReadOnlySession)
                    .accessibilityIdentifier("pw.save")
            }.navigationTitle("Change Password").navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("Cancel") { cancel() }.accessibilityIdentifier("pw.cancel") }
            .bannerMessages(container: container)
        }.onChange(of: scenePhase) { _, phase in if phase == .background { cancel() } }
        .onDisappear { retireSubmission() }.onReceive(NotificationCenter.default.publisher(for: AppContainer.didWipe, object: container)) { _ in cancel() }
    }
    private func wipe() { current = ""; newPassword = ""; confirm = ""; focus = nil }
    private func retireSubmission() {
        wipe(); submission?.cancel(); submission = nil; container.vault.cancelPasswordChange()
    }
    private func cancel() { retireSubmission(); dismiss() }
    private func secretBytes(_ value: String) -> SecretBytes {
        var bytes = Data(value.utf8)
        defer { bytes.resetBytes(in: 0..<bytes.count) }
        return .copying(bytes)
    }
    private func submit() {
        guard !container.vault.isReadOnlySession else { return }
        let auth = secretBytes(current), secret = secretBytes(newPassword)
        let useRecovery = recovery, gen = container.vault.lockGeneration
        wipe()
        submission = Task {
            defer { auth.wipe(); secret.wipe() }
            guard !Task.isCancelled, gen == container.vault.lockGeneration, !container.vault.isReadOnlySession else { return }
            if await container.vault.changePassword(credential: auth, recovery: useRecovery, newPassword: secret), !Task.isCancelled { dismiss() }
        }
    }
}

struct RotateRecoveryKeySheet: View {
    let container: AppContainer
    @Environment(\.dismiss) private var dismiss
    @State private var recovery = false
    @State private var current = ""
    @State private var submission: Task<Void, Never>?
    @Environment(\.scenePhase) private var scenePhase
    @FocusState private var focused: Bool
    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Picker("Authenticate with", selection: $recovery) {
                        Text("Current Password").tag(false); Text("Recovery Key").tag(true)
                    }.pickerStyle(.segmented).onChange(of: recovery) { _, _ in retireSubmission() }
                    SecureField(recovery ? "Current Recovery Key" : "Current Password", text: $current)
                        .focused($focused)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .textContentType(.password)
                        .accessibilityIdentifier("rk.current")
                } footer: {
                    Text("Generates a new one-time recovery key and immediately invalidates the previous one. Your password and files remain unchanged.")
                }
                Button("Rotate Recovery Key") { submit() }
                    .disabled(
                        (recovery ? current.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty : current.isEmpty)
                            || container.vault.isBusy || container.vault.isReadOnlySession
                    )
                    .accessibilityIdentifier("rk.rotate")
            }
            .navigationTitle("Rotate Recovery Key")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("Cancel") { cancel() }.accessibilityIdentifier("rk.cancel") }
            .bannerMessages(container: container)
        }
        .onChange(of: scenePhase) { _, phase in if phase == .background { cancel() } }
        .onDisappear { retireSubmission() }
        .onReceive(NotificationCenter.default.publisher(for: AppContainer.didWipe, object: container)) { _ in cancel() }
    }
    private func wipe() { current = ""; focused = false }
    private func retireSubmission() {
        wipe(); submission?.cancel(); submission = nil; container.vault.cancelPasswordChange()
    }
    private func cancel() { retireSubmission(); dismiss() }
    private func secretBytes(_ value: String) -> SecretBytes {
        var bytes = Data(value.utf8)
        defer { bytes.resetBytes(in: 0..<bytes.count) }
        return .copying(bytes)
    }
    private func submit() {
        guard !container.vault.isReadOnlySession else { return }
        let input = recovery ? current.trimmingCharacters(in: .whitespacesAndNewlines) : current
        let auth = secretBytes(input)
        let useRecovery = recovery, gen = container.vault.lockGeneration
        wipe()
        submission = Task {
            defer { auth.wipe() }
            guard !Task.isCancelled, gen == container.vault.lockGeneration, !container.vault.isReadOnlySession else { return }
            if await container.vault.rotateRecoveryKey(credential: auth, recovery: useRecovery), !Task.isCancelled {
                dismiss()
            }
        }
    }
}

struct PairDeviceSheet: View {
    let container: AppContainer
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase
    @State private var name = ""
    @State private var role = "rw"
    @State private var code: VaultPairingCode?
    @State private var busy = false

    var body: some View {
        NavigationStack {
            Form {
                if let code { pairing(code) } else {
                    Section {
                        TextField("Device name (optional)", text: $name)
                        Picker("Access", selection: $role) {
                            Text("Read & Write").tag("rw"); Text("Read Only").tag("ro")
                        }
                        Button("Create Pairing Code", action: create).disabled(busy)
                            .accessibilityIdentifier("pairDevice.create")
                    } footer: { Text("devices.pair.note") }
                }
                if let error = container.vault.devicesError { Text(verbatim: VaultMessage.localized(error)).foregroundStyle(.red) }
            }
            .navigationTitle("Pair New Device").navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("Done") { dismiss() } }
        }
        .onChange(of: scenePhase) { _, phase in if phase == .background { code = nil; dismiss() } }
        .onReceive(NotificationCenter.default.publisher(for: AppContainer.didWipe, object: container)) { _ in code = nil; dismiss() }
        .onDisappear { code = nil; Task { await container.vault.refreshDevices() } }
    }

    private func pairing(_ code: VaultPairingCode) -> some View {
        let expiry = Date(timeIntervalSince1970: Double(code.expiresAtMs) / 1000)
        return TimelineView(.periodic(from: .now, by: 1)) { context in
            VStack(spacing: 16) {
                if context.date < expiry {
                    QRCodeView(width: code.width, modules: code.modules)
                        .frame(maxWidth: 280).privacySensitive().accessibilityIdentifier("pairDevice.qr")
                    HStack(spacing: 4) {
                        Text("Expires in")
                        Text(timerInterval: context.date...expiry, countsDown: true).monospacedDigit()
                    }.font(.footnote).foregroundStyle(.secondary)
                    Button("Copy Pairing Link") {
                        UIPasteboard.general.setItems([[UTType.utf8PlainText.identifier: code.uri]], options: [.expirationDate: expiry])
                    }.accessibilityIdentifier("pairDevice.copy")
                } else {
                    Text("This pairing code has expired.")
                    Button("Create Pairing Code", action: create).disabled(busy)
                }
            }.frame(maxWidth: .infinity).buttonStyle(.borderless)
        }
    }

    private func create() {
        let hint = name.trimmingCharacters(in: .whitespacesAndNewlines), generation = container.vault.lockGeneration
        busy = true
        Task {
            defer { busy = false }
            let result = await container.vault.createDevicePairing(nameHint: hint.isEmpty ? nil : hint, role: role)
            if generation == container.vault.lockGeneration, scenePhase != .background { code = result }
        }
    }
}

/// Draws the QR modules on whole device pixels inside the mandatory 4-module white quiet zone.
private struct QRCodeView: View {
    let width: Int
    let modules: [Bool]
    @Environment(\.displayScale) private var displayScale

    var body: some View {
        Canvas { context, size in
            context.fill(Path(CGRect(origin: .zero, size: size)), with: .color(.white))
            guard width > 0, modules.count == width * width else { return }
            let side = min(size.width, size.height) * displayScale
            let module = (side / CGFloat(width + 8)).rounded(.down)
            let origin = ((side - module * CGFloat(width)) / 2).rounded(.down)
            var path = Path()
            for (index, dark) in modules.enumerated() where dark {
                path.addRect(CGRect(x: (origin + CGFloat(index % width) * module) / displayScale,
                                    y: (origin + CGFloat(index / width) * module) / displayScale,
                                    width: module / displayScale, height: module / displayScale))
            }
            context.fill(path, with: .color(.black), style: FillStyle(antialiased: false))
        }
        .aspectRatio(1, contentMode: .fit)
        .accessibilityElement().accessibilityLabel("Pairing QR code").accessibilityAddTraits(.isImage)
    }
}

struct UpdateConnectionSheet: View {
    let container: AppContainer
    @Environment(\.dismiss) private var dismiss
    @State private var url = ""
    @State private var token = ""
    @State private var name = ""
    @State private var warn = false
    @Environment(\.scenePhase) private var scenePhase
    private enum Field { case address, token, device }
    @FocusState private var focus: Field?
    @State private var submission: Task<Void, Never>?
    var body: some View {
        NavigationStack {
            Form {
                TextField("Server URL", text: $url).focused($focus, equals: .address).keyboardType(.URL).textInputAutocapitalization(.never).autocorrectionDisabled()
                SecureField("Bearer token", text: $token).focused($focus, equals: .token).textInputAutocapitalization(.never).autocorrectionDisabled()
                TextField("Device name", text: $name).focused($focus, equals: .device)
                Button("Save") { if VaultViewModel.isPlainHTTP(url) { warn = true } else { submit() } }.disabled(container.vault.isBusy || url.isEmpty || name.isEmpty || token.isEmpty)
            }.navigationTitle("Update Connection").toolbar { Button("Cancel") { clear(); dismiss() } }.bannerMessages(container: container)
            .alert("Unencrypted connection", isPresented: $warn) {
                Button("Continue") { submit() }; Button("Cancel", role: .cancel) {}
            } message: { Text("HTTP exposes your token and traffic to the network. Continue anyway?") }
        }.onChange(of: scenePhase) { _, phase in if phase == .background { clear(); dismiss() } }
        .onDisappear { clear() }.onReceive(NotificationCenter.default.publisher(for: AppContainer.didWipe, object: container)) { _ in clear(); dismiss() }
    }
    private func clear() {
        submission?.cancel(); submission = nil; url = ""; token = ""; name = ""; warn = false; focus = nil
    }
    private func submit() {
        let address = url, credential = token, device = name, gen = container.vault.lockGeneration
        clear()
        submission = Task {
            guard !Task.isCancelled, scenePhase == .active, gen == container.vault.lockGeneration, container.vault.screen == .unlocked else { return }
            if await container.vault.updateConnection(url: address, token: credential, deviceName: device), !Task.isCancelled { dismiss() }
        }
    }
}

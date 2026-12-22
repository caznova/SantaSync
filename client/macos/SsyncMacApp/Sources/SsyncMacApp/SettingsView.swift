import AppKit
import SsyncMacCore
import SwiftUI

struct SettingsView: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var prefs: AppPreferences
    @EnvironmentObject private var explorer: ExplorerUIState
    @Environment(\.openWindow) private var openWindow
    @Binding var page: Page
    @State private var confirmReset = false
    @State private var aliasDraft = ""
    @State private var newInstanceAlias = ""

    var body: some View {
        ScrollViewReader { scrollProxy in
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text("Settings").font(.title3.bold())
                    Spacer()
                    Button {
                        page = .main
                    } label: {
                        Label("Done", systemImage: "checkmark")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                }

                GroupBox("Host Instances & Stealth Mode") {
                    VStack(alignment: .leading, spacing: 8) {
                        Toggle("Stealth Lock Screen (auto-route by password)", isOn: $prefs.stealthLockScreen)
                        Text(
                            prefs.stealthLockScreen
                                ? "Host picker is hidden while locked. Typing each vault’s password automatically unlocks and connects to its matching host."
                                : "Lock screen shows an instance selector before password entry."
                        )
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)

                        Divider()

                        HStack(spacing: 6) {
                            TextField("Active vault alias", text: $aliasDraft)
                                .textFieldStyle(.roundedBorder)
                                .controlSize(.small)
                            Button("Rename") {
                                prefs.renameHostInstance(id: prefs.activeInstanceID, alias: aliasDraft)
                            }
                            .controlSize(.small)
                            .disabled(aliasDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                        }

                        ForEach(prefs.hostInstances) { slot in
                            HStack(spacing: 8) {
                                Image(systemName: slot.id == prefs.activeInstanceID ? "checkmark.circle.fill" : "server.rack")
                                    .foregroundStyle(slot.id == prefs.activeInstanceID ? .green : .secondary)
                                Text(slot.alias)
                                    .font(.callout.weight(slot.id == prefs.activeInstanceID ? .semibold : .regular))
                                    .lineLimit(1)
                                Spacer()
                                if slot.id == prefs.activeInstanceID {
                                    Text("Active")
                                        .font(.caption2.weight(.semibold))
                                        .foregroundStyle(.green)
                                        .padding(.horizontal, 6)
                                        .padding(.vertical, 2)
                                        .background(Color.green.opacity(0.12), in: Capsule())
                                } else {
                                    Button("Switch") {
                                        Task {
                                            await vm.switchHostInstance(to: slot.id)
                                            page = .main
                                        }
                                    }
                                    .controlSize(.mini)
                                    .disabled(vm.isBusy)
                                }
                            }
                        }

                        HStack(spacing: 6) {
                            TextField("New host label (optional)", text: $newInstanceAlias)
                                .textFieldStyle(.roundedBorder)
                                .controlSize(.small)
                            Button {
                                let label = newInstanceAlias
                                newInstanceAlias = ""
                                Task {
                                    await vm.beginAddHostInstance(alias: label)
                                    page = .main
                                }
                            } label: {
                                Label("Add Host…", systemImage: "plus")
                            }
                            .controlSize(.small)
                            .disabled(vm.isBusy)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(4)
                }

                GroupBox("Mount") {
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Text(prefs.displayMountPath).font(.callout.monospaced()).lineLimit(1).truncationMode(.middle)
                            Spacer()
                            Button("Choose…") { MountPathPanel.choose(prefs) }
                            Button("Default") { prefs.mountPath = AppPreferences.defaultMountPath }
                                .disabled(prefs.expandedMountPath == AppPreferences.defaultMountPath)
                        }
                        MountModePicker()
                        if vm.isMounted {
                            HStack {
                                Text("Takes effect at the next mount.").font(.caption).foregroundStyle(.secondary)
                                Spacer()
                                RemountButton()
                            }
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(4)
                }

                GroupBox("Auto-Lock") {
                    VStack(alignment: .leading, spacing: 6) {
                        Toggle("Lock when the Mac sleeps", isOn: $prefs.lockOnSleep)
                        Toggle("Lock when the screen locks", isOn: $prefs.lockOnScreenLock)
                        HStack {
                            Text("Lock after idle")
                            Spacer()
                            Picker("Lock after idle", selection: $prefs.idleTimeout) {
                                ForEach(IdleTimeout.allCases) { Text($0.label).tag($0) }
                            }
                            .labelsHidden()
                            .fixedSize()
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(4)
                }

                GroupBox("Touch ID") {
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Text("Status")
                            Spacer()
                            Label(
                                vm.biometryStatus.displayName,
                                systemImage: vm.biometryStatus == .touchID ? "touchid" : "lock")
                                .foregroundStyle(vm.biometryStatus == .unavailable ? .secondary : .primary)
                        }
                        HStack {
                            Text("Saved session")
                            Spacer()
                            Text(vm.hasSavedSession ? "Yes" : "No").foregroundStyle(.secondary)
                        }
                        Toggle("Remember session with Touch ID", isOn: $prefs.rememberWithTouchID)
                            .disabled(!vm.biometryStatus.canRemember)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(4)
                }

                GroupBox("Bandwidth") {
                    VStack(alignment: .leading, spacing: 6) {
                        BandwidthLimitPicker(direction: .upload, compact: true)
                        BandwidthLimitPicker(direction: .download, compact: true)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(4)
                }

                GroupBox("Startup") {
                    LaunchAtLoginToggle()
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(4)
                }

                GroupBox("Vault Security") {
                    VStack(alignment: .leading, spacing: 8) {
                        VaultPasswordRow(action: changePassword)
                        Divider()
                        VaultRecoveryKeyRow(action: rotateRecoveryKey)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(4)
                }

                GroupBox("Server") {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(verbatim: vm.status?.serverURL ?? "Not set up")
                            .font(.callout.monospaced())
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .foregroundStyle(.secondary)
                        HStack {
                            if vm.vaultState != .unlocked {
                                Text("Unlock to change server or token.")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                            Spacer()
                            Button("Change Server / Token…") { changeServer() }
                                .disabled(vm.vaultState != .unlocked || vm.isBusy)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(4)
                }

                GroupBox("Connected Devices") {
                    ConnectedDevicesBox()
                }

                GroupBox("Synced Folders") {
                    SyncedFoldersBox()
                }
                GroupBox("Version History & Trash") {
                    VersionHistoryLimitControl()
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(4)
                }

                GroupBox("Storage") {
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Text("Local data")
                            Spacer()
                            Text(UserMessages.bytes(vm.storage?.totalBytes ?? 0)).foregroundStyle(.secondary)
                                .monospacedDigit()
                        }
                        HStack {
                            Text("Last Sync")
                            Spacer()
                            Text(lastSyncLine).foregroundStyle(.secondary)
                        }
                        SpaceReservePicker(label: "Keep free")
                            .help("Minimum free space to keep on this Mac. Downloads stop before going below it.")
                        HStack {
                            Button("Clear Cache") { Task { await vm.clearCache() } }
                                .disabled(vm.vaultState != .unlocked || vm.isBusy)
                            Spacer()
                            Button("Forget Local Vault…", role: .destructive) {
                                withAnimation(.easeInOut(duration: 0.15)) {
                                    confirmReset = true
                                }
                                DispatchQueue.main.async {
                                    withAnimation(.easeInOut(duration: 0.18)) {
                                        scrollProxy.scrollTo("confirm-reset-local-vault", anchor: .bottom)
                                    }
                                }
                            }
                            .disabled(vm.isBusy || vm.vaultState == .notConfigured || confirmReset)
                        }

                        if confirmReset {
                            VStack(alignment: .leading, spacing: 8) {
                                Label("Forget the local vault on this Mac?", systemImage: "exclamationmark.triangle.fill")
                                    .font(.callout.weight(.semibold))
                                    .foregroundStyle(.red)
                                Text(ForgetCopy.message)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                    .fixedSize(horizontal: false, vertical: true)
                                HStack {
                                    Button("Cancel") {
                                        withAnimation(.easeInOut(duration: 0.15)) {
                                            confirmReset = false
                                        }
                                    }
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                                    .disabled(vm.isBusy)
                                    Spacer()
                                    Button(role: .destructive) {
                                        confirmReset = false
                                        Task {
                                            await vm.resetLocalVault()
                                            page = .main
                                        }
                                    } label: {
                                        Text("Remove Local Vault Data")
                                            .fontWeight(.semibold)
                                    }
                                    .buttonStyle(.borderedProminent)
                                    .tint(.red)
                                    .controlSize(.small)
                                    .disabled(vm.isBusy)
                                }
                            }
                            .padding(10)
                            .background(Color.red.opacity(0.08), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            .overlay(
                                RoundedRectangle(cornerRadius: 8, style: .continuous)
                                    .strokeBorder(Color.red.opacity(0.28), lineWidth: 1)
                            )
                            .id("confirm-reset-local-vault")
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(4)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(14)
        }
        }
        .frame(maxWidth: .infinity)
        .frame(height: 540)
        .onChange(of: prefs.lockOnSleep) { _, _ in vm.preferencesChanged() }
        .onChange(of: prefs.lockOnScreenLock) { _, _ in vm.preferencesChanged() }
        .onChange(of: prefs.idleTimeout) { _, _ in vm.preferencesChanged() }
        .onChange(of: prefs.rememberWithTouchID) { _, _ in vm.preferencesChanged() }
        .onAppear {
            vm.refreshSessionAvailability()
            aliasDraft = prefs.activeInstanceAlias
            Task {
                await vm.refreshDevices()
                await vm.refreshSyncFolders()
            }
        }
        .onChange(of: prefs.activeInstanceID) { _, _ in
            aliasDraft = prefs.activeInstanceAlias
            confirmReset = false
        }
    }

    /// Presents the Change Vault Password sheet on the Vault Browser window (never from the menu
    /// bar popover: `.sheet` inside `MenuBarExtra(.window)` breaks text input on macOS).
    private func changePassword() {
        explorer.requestBrowserSheet(.changePassword) { openVaultBrowser(openWindow) }
    }

    private func rotateRecoveryKey() {
        explorer.requestBrowserSheet(.rotateRecoveryKey) { openVaultBrowser(openWindow) }
    }

    private var lastSyncLine: String {
        guard let date = vm.status?.lastSync else { return "Never" }
        return date.formatted(date: .abbreviated, time: .shortened)
    }

    /// Presents the Change Server / Token sheet on the Vault Browser window.
    private func changeServer() {
        explorer.requestBrowserSheet(.changeServer) { openVaultBrowser(openWindow) }
    }
}

/// Applies the mount path and mode now; prominent when they differ from the current mount.
struct RemountButton: View {
    @EnvironmentObject private var vm: VaultViewModel

    var body: some View {
        let button = Button("Remount Now") { Task { await vm.remount() } }
            .controlSize(.small)
            .disabled(vm.isBusy)
            .help("Unmounts and mounts again with the settings above.")
        if vm.mountSettingsChanged {
            button.buttonStyle(.borderedProminent)
        } else {
            button.buttonStyle(.bordered)
        }
    }
}

/// Segmented "Mount as" control with a caption for the selected mode.
struct MountModePicker: View {
    @EnvironmentObject private var prefs: AppPreferences

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Picker("Mount as", selection: $prefs.mountMode) {
                ForEach(MountMode.allCases) { Text($0.label).tag($0) }
            }
            .pickerStyle(.segmented)
            .fixedSize()
            Text(prefs.mountMode.description)
                .font(.caption).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }
}

@MainActor
enum MountPathPanel {
    /// Asks for a folder to use as the mount point and stores it in the preferences.
    static func choose(_ prefs: AppPreferences) {
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.canCreateDirectories = true
        panel.allowsMultipleSelection = false
        panel.prompt = "Use as Mount Point"
        panel.directoryURL = URL(fileURLWithPath: prefs.expandedMountPath).deletingLastPathComponent()
        WindowActivationCoordinator.shared.activateApp()
        guard panel.runModal() == .OK, let url = panel.url else { return }
        prefs.mountPath = url.path
    }
}

/// Crisp QR rendering of a pairing's `modules` grid (`width x width`, row-major) with a
/// four-module quiet zone, scaled through `Canvas` so it stays scannable at any size.
struct PairingQrCanvas: View {
    let qr: DevicePairingQr

    var body: some View {
        Canvas { context, size in
            let quiet = 4
            let total = CGFloat(qr.width) + CGFloat(quiet * 2)
            guard total > 0, qr.modules.count == Int(qr.width) * Int(qr.width) else { return }
            let scale = min(size.width, size.height) / total
            let originX = (size.width - scale * total) / 2
            let originY = (size.height - scale * total) / 2
            for (i, dark) in qr.modules.enumerated() where dark {
                let rect = CGRect(
                    x: originX + CGFloat(i % Int(qr.width) + quiet) * scale,
                    y: originY + CGFloat(i / Int(qr.width) + quiet) * scale,
                    width: scale, height: scale)
                context.fill(Path(rect), with: .color(.black))
            }
        }
        .aspectRatio(1, contentMode: .fit)
        .accessibilityLabel("Pairing QR code")
    }
}

/// Inline card behind "Pair New Device…": creates a pairing and renders its QR, pairing code,
/// expiry and a Copy Pairing Link button. Inline (not `.sheet`) because sheets break text input
/// inside `MenuBarExtra(.window)`.
struct PairDeviceCard: View {
    @EnvironmentObject private var vm: VaultViewModel
    let onDone: () -> Void
    @State private var nameHint = ""
    @State private var role = "rw"
    @State private var ttlSeconds: UInt32 = 300

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let qr = vm.pairingQR {
                HStack(alignment: .top, spacing: 12) {
                    PairingQrCanvas(qr: qr)
                        .frame(width: 180, height: 180)
                        .padding(6)
                        .background(.white, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .strokeBorder(Color.primary.opacity(0.15), lineWidth: 1))
                    VStack(alignment: .leading, spacing: 4) {
                        Text("Scan with sSync on the other device, or share the link.")
                            .font(.caption).foregroundStyle(.secondary)
                        Text("Code \(qr.pairingCode)").font(.callout.monospaced())
                        Text("Role \(qr.role.uppercased())")
                            .font(.caption).foregroundStyle(.secondary)
                        if let expires = qr.expiresAt {
                            Text("Expires \(expires.formatted(date: .omitted, time: .shortened))")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                        HStack(spacing: 6) {
                            Button("Copy Pairing Link") {
                                NSPasteboard.general.clearContents()
                                NSPasteboard.general.setString(qr.uri, forType: .string)
                            }
                            .controlSize(.small)
                            Button("Done") {
                                vm.dismissDevicePairing()
                                onDone()
                            }
                            .controlSize(.small)
                        }
                    }
                }
            } else {
                TextField("Device name (optional)", text: $nameHint)
                    .textFieldStyle(.roundedBorder).controlSize(.small)
                Picker("Role", selection: $role) {
                    Text("Read & Write").tag("rw")
                    Text("Read Only").tag("ro")
                }
                .pickerStyle(.segmented).controlSize(.small)
                Picker("Expires after", selection: $ttlSeconds) {
                    Text("5 minutes").tag(UInt32(300))
                    Text("15 minutes").tag(UInt32(900))
                }
                .labelsHidden().controlSize(.small)
                HStack {
                    Spacer()
                    Button("Cancel") {
                        vm.dismissDevicePairing()
                        onDone()
                    }
                    .controlSize(.small)
                    Button("Create QR") {
                        Task {
                            await vm.createDevicePairing(
                                nameHint: nameHint, role: role, ttlSeconds: ttlSeconds)
                        }
                    }
                    .controlSize(.small)
                    .buttonStyle(.borderedProminent)
                    .disabled(vm.isBusy)
                }
            }
        }
        .padding(10)
        .background(Color.primary.opacity(0.035), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
    }
}

/// Inline card behind "Add Folder…": local folder via `NSOpenPanel`, remote vault path,
/// two-way toggle and interval. Notes `.ssyncignore` support.
struct AddSyncFolderCard: View {
    @EnvironmentObject private var vm: VaultViewModel
    let onDone: () -> Void
    @State private var localPath = ""
    @State private var remotePath = ""
    @State private var twoWay = true
    @State private var intervalMinutes = 15

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                TextField("Local folder", text: $localPath)
                    .textFieldStyle(.roundedBorder).controlSize(.small)
                Button("Choose…") { chooseLocalFolder() }
                    .controlSize(.small)
            }
            TextField("Remote vault path (e.g. /Docs)", text: $remotePath)
                .textFieldStyle(.roundedBorder).controlSize(.small)
            HStack {
                Toggle("Two-Way", isOn: $twoWay)
                    .toggleStyle(.checkbox).controlSize(.small)
                Spacer()
                Picker("Every", selection: $intervalMinutes) {
                    Text("5 min").tag(5)
                    Text("15 min").tag(15)
                    Text("1 hour").tag(60)
                    Text("1 day").tag(1440)
                }
                .labelsHidden().controlSize(.small)
            }
            Text("Files matching .ssyncignore in the folder are skipped.")
                .font(.caption).foregroundStyle(.secondary)
            HStack {
                Spacer()
                Button("Cancel") { onDone() }
                    .controlSize(.small)
                Button("Add Folder") {
                    let (local, remote, both, secs) =
                        (localPath, remotePath, twoWay, UInt64(intervalMinutes) * 60)
                    Task {
                        await vm.addSyncFolder(
                            localPath: local, remotePath: remote, twoWay: both, intervalSecs: secs)
                        onDone()
                    }
                }
                .controlSize(.small)
                .buttonStyle(.borderedProminent)
                .disabled(
                    localPath.trimmingCharacters(in: .whitespaces).isEmpty
                        || remotePath.trimmingCharacters(in: .whitespaces).isEmpty)
            }
        }
        .padding(10)
        .background(Color.primary.opacity(0.035), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
    }

    private func chooseLocalFolder() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        panel.prompt = "Choose"
        if panel.runModal() == .OK, let url = panel.url {
            localPath = url.path
            if remotePath.trimmingCharacters(in: .whitespaces).isEmpty {
                remotePath = "/" + url.lastPathComponent
            }
        }
    }
}

private func formattedSyncTime(_ ms: Int64?) -> String {
    guard let ms, ms > 0 else { return "Never" }
    return Date(timeIntervalSince1970: Double(ms) / 1000).formatted(date: .abbreviated, time: .shortened)
}

private func formattedSyncTime(_ ms: UInt64?) -> String {
    guard let ms, ms > 0 else { return "Never" }
    return Date(timeIntervalSince1970: Double(ms) / 1000).formatted(date: .abbreviated, time: .shortened)
}

private func intervalText(_ secs: UInt64) -> String {
    if secs >= 3600, secs % 3600 == 0 { return secs % 86_400 == 0 ? "\(secs / 86_400) day(s)" : "\(secs / 3600) h" }
    if secs % 60 == 0 { return "\(secs / 60) min" }
    return "\(secs) s"
}

/// Connected Devices list with the inline Pair New Device card.
struct ConnectedDevicesBox: View {
    @EnvironmentObject private var vm: VaultViewModel
    @State private var pairCardVisible = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("Devices registered with the server.")
                    .font(.caption).foregroundStyle(.secondary)
                Spacer()
                Button(pairCardVisible ? "Close" : "Pair New Device…") {
                    if pairCardVisible { vm.dismissDevicePairing() }
                    pairCardVisible.toggle()
                }
                .controlSize(.small)
                .disabled(vm.vaultState != .unlocked || vm.isBusy)
            }
            if pairCardVisible {
                PairDeviceCard(onDone: { pairCardVisible = false })
            }
            if vm.devices.isEmpty {
                Text(vm.vaultState == .unlocked ? "No devices registered." : "Unlock to see registered devices.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            ForEach(vm.devices) { device in
                DeviceRow(device: device)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(4)
    }
}

/// One registered device: name, This Mac badge, role, last sync and a confirmed Revoke.
struct DeviceRow: View {
    @EnvironmentObject private var vm: VaultViewModel
    let device: PairedDevice
    @State private var confirmingRevoke = false

    var body: some View {
        if confirmingRevoke {
            HStack(spacing: 6) {
                Label("Revoke \(device.name)?", systemImage: "exclamationmark.triangle.fill")
                    .font(.callout).foregroundStyle(.red)
                Spacer()
                Button("Cancel") { confirmingRevoke = false }
                    .controlSize(.small)
                Button("Revoke") {
                    confirmingRevoke = false
                    Task { await vm.revokeDevice(device) }
                }
                .buttonStyle(.borderedProminent).tint(.red).controlSize(.small)
                .disabled(vm.isBusy)
            }
        } else {
            HStack(spacing: 8) {
                Image(systemName: device.isCurrent ? "desktopcomputer" : "laptopcomputer")
                    .foregroundStyle(.secondary)
                VStack(alignment: .leading, spacing: 1) {
                    HStack(spacing: 4) {
                        Text(device.name).font(.callout.weight(.medium))
                        if device.isCurrent {
                            Text("This Mac")
                                .font(.caption2.weight(.semibold))
                                .padding(.horizontal, 5).padding(.vertical, 1)
                                .background(Color.accentColor.opacity(0.15), in: Capsule())
                        }
                    }
                    Text("\(device.role == "rw" ? "RW" : "RO") · Last sync \(formattedSyncTime(device.lastSyncAtMs))")
                        .font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                if device.revocable && !device.isCurrent {
                    Button("Revoke", role: .destructive) { confirmingRevoke = true }
                        .controlSize(.small)
                        .disabled(vm.isBusy)
                }
            }
        }
    }
}

/// Synced Folders section with the inline Add Folder card.
struct SyncedFoldersBox: View {
    @EnvironmentObject private var vm: VaultViewModel
    @State private var addFolderVisible = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if vm.syncFolders.isEmpty {
                Text(vm.vaultState == .unlocked
                    ? "No folder pairs configured."
                    : "Unlock to configure sync folders.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            ForEach(vm.syncFolders) { folder in
                SyncFolderRow(folder: folder)
            }
            if addFolderVisible {
                AddSyncFolderCard(onDone: { addFolderVisible = false })
            }
            HStack {
                Button(addFolderVisible ? "Close" : "Add Folder…") { addFolderVisible.toggle() }
                    .controlSize(.small)
                    .disabled(vm.vaultState != .unlocked || vm.isBusy)
                Spacer()
                Text("Files matching .ssyncignore are skipped.")
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(4)
    }
}

/// One configured folder pair: paths, badges, interval, last sync, status/error and controls.
struct SyncFolderRow: View {
    @EnvironmentObject private var vm: VaultViewModel
    let folder: SyncFolderInfo
    @State private var confirmingRemove = false

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(spacing: 6) {
                Image(systemName: folder.twoWay ? "arrow.left.arrow.right" : "arrow.right")
                    .foregroundStyle(.secondary)
                    .help(folder.twoWay ? "Two-Way" : "One-Way")
                Text("\(folder.localPath) \(folder.twoWay ? "↔" : "→") \(folder.remotePath)")
                    .font(.callout.monospaced())
                    .lineLimit(1).truncationMode(.middle)
                Spacer()
                Toggle("Enabled", isOn: Binding(
                    get: { folder.enabled },
                    set: { enabled in Task { await vm.setSyncFolderEnabled(folder, enabled: enabled) } }))
                    .labelsHidden().toggleStyle(.switch).controlSize(.mini)
                Button("Sync Now") { Task { await vm.runSyncFolder(folder) } }
                    .controlSize(.mini)
                    .disabled(vm.isBusy || !folder.enabled)
                if confirmingRemove {
                    Button("Confirm Remove") {
                        confirmingRemove = false
                        Task { await vm.removeSyncFolder(folder) }
                    }
                    .controlSize(.mini).tint(.red)
                    Button("Cancel") { confirmingRemove = false }
                        .controlSize(.mini)
                } else {
                    Button("Remove", role: .destructive) { confirmingRemove = true }
                        .controlSize(.mini)
                }
            }
            HStack(spacing: 8) {
                Text(folder.twoWay ? "Two-Way" : "One-Way")
                Text("every \(intervalText(folder.intervalSecs))")
                Text("Last sync \(formattedSyncTime(folder.lastSyncAtMs))")
                if let error = folder.lastError {
                    Text(error).foregroundStyle(.red).lineLimit(1)
                } else if let status = folder.lastStatus {
                    Text(status).lineLimit(1)
                }
            }
            .font(.caption).foregroundStyle(.secondary)
        }
    }
}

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

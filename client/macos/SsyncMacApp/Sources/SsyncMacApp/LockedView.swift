import SsyncMacCore
import SwiftUI

struct LockedView: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var prefs: AppPreferences
    @State private var secret = ""
    @State private var useRecoveryKey = false
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            if vm.recoveryAuthenticationRequired {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "exclamationmark.shield.fill")
                        .foregroundStyle(.orange)
                    Text(
                        "The previous lock was not confirmed. Pending staged changes are still held in memory — unlock to finish syncing before quitting."
                    )
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
                }
                .padding(9)
                .background(Color.orange.opacity(0.1), in: RoundedRectangle(cornerRadius: 9, style: .continuous))
            }

            HStack(spacing: 12) {
                ZStack {
                    Circle()
                        .fill(Color.accentColor.opacity(0.13))
                        .frame(width: 44, height: 44)
                    Image(systemName: "lock.shield.fill")
                        .font(.system(size: 21, weight: .semibold))
                        .foregroundStyle(.tint)
                }
                VStack(alignment: .leading, spacing: 2) {
                    Text(vm.recoveryAuthenticationRequired ? "Recovery Required" : "Vault Locked")
                        .font(.headline)
                    Text(
                        vm.status?.deviceName.map { "Ready to unlock on \($0)" }
                            ?? "Enter your password to decrypt your vault"
                    )
                    .font(.caption)
                    .foregroundStyle(.secondary)
                }
                Spacer()
            }
            .padding(10)
            .background(Color.primary.opacity(0.035), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(Color.primary.opacity(0.07), lineWidth: 1)
            )

            if vm.sessionRevokeFailed {
                Label(
                    "The saved Touch ID session could not be removed. It stays usable until a later Lock & Require Password succeeds.",
                    systemImage: "exclamationmark.shield"
                )
                .font(.caption)
                .foregroundStyle(.orange)
            }

            if !prefs.stealthLockScreen {
                HStack(spacing: 8) {
                    Image(systemName: "server.rack")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Picker("Host", selection: $vm.selectedLockSlotID) {
                        Text("Auto (by password)").tag("auto")
                        ForEach(prefs.hostInstances) { slot in
                            Text(slot.alias).tag(slot.id)
                        }
                    }
                    .labelsHidden()
                    .controlSize(.small)
                    Button {
                        Task { await vm.beginAddHostInstance() }
                    } label: {
                        Image(systemName: "plus.circle")
                    }
                    .buttonStyle(.borderless)
                    .help("Add a new host instance")
                    .disabled(vm.isBusy || vm.recoveryAuthenticationRequired)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 7)
                .background(Color.primary.opacity(0.03), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            }

            if vm.canUnlockWithTouchID {
                Button {
                    Task { await vm.unlockWithTouchID() }
                } label: {
                    Label("Unlock with Touch ID", systemImage: "touchid")
                        .font(.callout.weight(.semibold))
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.large)
                .disabled(vm.isBusy)

                HStack(spacing: 8) {
                    Rectangle().fill(Color.primary.opacity(0.1)).frame(height: 1)
                    Text("or use password")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                    Rectangle().fill(Color.primary.opacity(0.1)).frame(height: 1)
                }
            }

            VStack(alignment: .leading, spacing: 8) {
                Picker("", selection: $useRecoveryKey) {
                    Text("Password").tag(false)
                    Text("Recovery Key").tag(true)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .onChange(of: useRecoveryKey) { _, _ in secret = "" }

                SecureField(useRecoveryKey ? "Enter recovery key" : "Enter vault password", text: $secret)
                    .textFieldStyle(.roundedBorder)
                    .controlSize(.large)
                    .focused($focused)
                    .onSubmit(unlock)

                if vm.canUnlockWithTouchID {
                    Button(action: unlock) {
                        Text(useRecoveryKey ? "Unlock with Recovery Key" : "Unlock with Password")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.large)
                    .keyboardShortcut(.defaultAction)
                    .disabled(secret.isEmpty || vm.isBusy)
                } else {
                    Button(action: unlock) {
                        Label("Unlock Vault", systemImage: "lock.open.fill")
                            .font(.callout.weight(.semibold))
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.large)
                    .keyboardShortcut(.defaultAction)
                    .disabled(secret.isEmpty || vm.isBusy)
                }
            }

            VStack(alignment: .leading, spacing: 6) {
                if vm.biometryStatus.canRemember {
                    Toggle(
                        vm.biometryStatus == .touchID ? "Remember with Touch ID" : "Remember (ask for Mac password)",
                        isOn: $prefs.rememberWithTouchID
                    )
                }
                Toggle("Auto-mount at \(prefs.displayMountPath)", isOn: $prefs.autoMount)
                Toggle("Open in Finder after unlocking", isOn: $prefs.openFinderOnUnlock)
                    .disabled(!prefs.autoMount)
            }
            .toggleStyle(.checkbox)
            .font(.caption)
            .foregroundStyle(.secondary)
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color.primary.opacity(0.03), in: RoundedRectangle(cornerRadius: 9, style: .continuous))
            .onChange(of: prefs.rememberWithTouchID) { _, _ in vm.preferencesChanged() }
        }
        .onAppear {
            vm.refreshSessionAvailability()
            // Focus on the next runloop tick: the popover window may not be key yet in `onAppear`.
            DispatchQueue.main.async { focused = !vm.canUnlockWithTouchID }
        }
    }

    private func unlock() {
        let s = secret
        let method: UnlockMethod = useRecoveryKey ? .recoveryKey : .password
        secret = ""
        Task { await vm.unlock(secret: s, method: method) }
    }
}

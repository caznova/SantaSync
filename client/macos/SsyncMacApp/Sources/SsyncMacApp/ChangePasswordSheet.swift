import SsyncMacCore
import SwiftUI

/// How the user proves they may change the vault password.
enum PasswordChangeMethod: String, CaseIterable, Identifiable {
    case currentPassword
    case recoveryKey

    var id: Self { self }

    var label: String {
        switch self {
        case .currentPassword: "Current Password"
        case .recoveryKey: "Recovery Key"
        }
    }
}

/// Changes the vault password (`change_password`) with the current password or the recovery key.
/// Every secret lives only in this view's state and is cleared on submit, cancel, disappear and lock.
struct ChangePasswordSheet: View {
    @EnvironmentObject private var vm: VaultViewModel
    @Environment(\.dismiss) private var dismiss

    @State private var method: PasswordChangeMethod = .currentPassword
    @State private var authSecret = ""
    @State private var newPassword = ""
    @State private var confirmPassword = ""
    @State private var submitting = false
    @FocusState private var focusedField: Field?

    private enum Field { case auth, new, confirm }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 4) {
                Text("Change Vault Password").font(.title3.bold())
                Text("Re-wraps the vault key on the server. Existing files are not re-encrypted.")
                    .font(.callout).foregroundStyle(.secondary)
            }
            .padding([.horizontal, .top], 20)

            Form {
                Section {
                    Picker("Verify with", selection: $method) {
                        ForEach(PasswordChangeMethod.allCases) { Text($0.label).tag($0) }
                    }
                    .pickerStyle(.segmented)
                    if method == .currentPassword {
                        SecureField("Current password", text: $authSecret)
                            .textContentType(.password)
                            .focused($focusedField, equals: .auth)
                    } else {
                        SecureField("Recovery key", text: $authSecret, prompt: Text("XXXX-XXXX-…"))
                            .focused($focusedField, equals: .auth)
                    }
                } footer: {
                    if method == .recoveryKey {
                        Text("Use this if you forgot the current password or unlocked with Touch ID.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }

                Section {
                    SecureField("New password", text: $newPassword)
                        .textContentType(.newPassword)
                        .focused($focusedField, equals: .new)
                    SecureField("Confirm new password", text: $confirmPassword)
                        .textContentType(.newPassword)
                        .focused($focusedField, equals: .confirm)
                        .onSubmit { if canSubmit { submit() } }
                } footer: {
                    VStack(alignment: .leading, spacing: 6) {
                        if let hint = inlineHint {
                            Label(hint, systemImage: "exclamationmark.circle")
                                .font(.caption).foregroundStyle(.orange)
                        }
                        Text("Your recovery key stays the same. Other devices accept the old password until their next sync.")
                            .font(.caption).foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }
            .formStyle(.grouped)
            .disabled(submitting)

            HStack {
                if submitting {
                    ProgressView().controlSize(.small)
                    Text("Changing password…").font(.callout).foregroundStyle(.secondary)
                }
                Spacer()
                Button("Cancel", role: .cancel) { close() }
                    .keyboardShortcut(.cancelAction)
                Button("Change Password") { submit() }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canSubmit)
            }
            .padding([.horizontal, .bottom], 20)
        }
        .frame(width: 460)
        .activateSheetWindow()
        .onAppear {
            // Focus on the next runloop tick: the sheet window is not key yet in `onAppear`.
            DispatchQueue.main.async { focusedField = .auth }
        }
        .onChange(of: method) { _, _ in
            authSecret = ""
            focusedField = .auth
        }
        .onChange(of: vm.screen) { _, screen in
            if screen != .unlocked { close() }
        }
        .onDisappear(perform: clear)
    }

    private var auth: PasswordChangeAuth {
        switch method {
        case .currentPassword: .currentPassword(authSecret)
        case .recoveryKey: .recoveryKey(authSecret)
        }
    }

    private var isValid: Bool {
        VaultViewModel.passwordChangeProblem(auth: auth, newPassword: newPassword, confirmPassword: confirmPassword)
            == nil
    }

    private var canSubmit: Bool { isValid && !submitting && !vm.isBusy && vm.vaultState == .unlocked }

    /// Only the problems worth pointing at while typing; empty fields just keep the button disabled.
    private var inlineHint: String? {
        if !confirmPassword.isEmpty && newPassword != confirmPassword { return "New passwords do not match." }
        if method == .currentPassword && !newPassword.isEmpty && authSecret == newPassword {
            return "Choose a new password that differs from the current one."
        }
        return nil
    }

    private func submit() {
        guard canSubmit else { return }
        let (a, n, c) = (auth, newPassword, confirmPassword)
        clear()
        submitting = true
        Task {
            let ok = await vm.changePassword(auth: a, newPassword: n, confirmPassword: c)
            submitting = false
            if ok || vm.vaultState != .unlocked {
                dismiss()
            } else {
                focusedField = .auth
            }
        }
    }

    private func close() {
        clear()
        dismiss()
    }

    private func clear() {
        authSecret = ""
        newPassword = ""
        confirmPassword = ""
    }
}

/// The "Vault Password" row with its `Change Password…` button, shared by Settings and Storage & Server.
struct VaultPasswordRow: View {
    @EnvironmentObject private var vm: VaultViewModel
    private let action: () -> Void

    /// Runs `action` when the user clicks `Change Password…` (usually presents a sheet on the
    /// Vault Browser window, never on the `MenuBarExtra` window).
    init(action: @escaping () -> Void) {
        self.action = action
    }

    /// Convenience for callers that drive a boolean sheet binding directly.
    init(isPresented: Binding<Bool>) {
        self.action = { isPresented.wrappedValue = true }
    }

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: 2) {
                Text("Vault Password")
                Text(caption).font(.caption).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer()
            Button("Change Password…", action: action)
                .disabled(vm.vaultState != .unlocked || vm.isBusy || vm.isReadOnly)
        }
    }

    private var caption: String {
        if vm.vaultState == .unlocked && vm.isReadOnly {
            return "This server token is read-only, so the password cannot be changed here."
        }
        return vm.vaultState == .unlocked
            ? "Use your current password or recovery key. Files are not re-encrypted."
            : "Unlock the vault to change its password."
    }
}

/// The "Recovery Key" row with its `Rotate Recovery Key…` button, shared by Settings and Storage & Server.
struct VaultRecoveryKeyRow: View {
    @EnvironmentObject private var vm: VaultViewModel
    private let action: () -> Void

    init(action: @escaping () -> Void) {
        self.action = action
    }

    init(isPresented: Binding<Bool>) {
        self.action = { isPresented.wrappedValue = true }
    }

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: 2) {
                Text("Recovery Key")
                Text(caption).font(.caption).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer()
            Button("Rotate Recovery Key…", action: action)
                .disabled(vm.vaultState != .unlocked || vm.isBusy || vm.isReadOnly)
        }
    }

    private var caption: String {
        if vm.vaultState == .unlocked && vm.isReadOnly {
            return "This server token is read-only, so the recovery key cannot be rotated here."
        }
        return vm.vaultState == .unlocked
            ? "Issues a new one-time recovery key and invalidates the previous one."
            : "Unlock the vault to rotate its recovery key."
    }
}

/// Rotates the vault recovery key (`rotate_recovery_key`) and shows the new one-time key in-sheet.
struct RotateRecoveryKeySheet: View {
    @EnvironmentObject private var vm: VaultViewModel
    @Environment(\.dismiss) private var dismiss

    @State private var method: PasswordChangeMethod = .currentPassword
    @State private var authSecret = ""
    @State private var submitting = false
    @State private var rotatedResult: InitVaultResult?
    @State private var confirmed = false
    @State private var copied = false
    @State private var pasteboard = RecoveryKeyPasteboard()
    @FocusState private var focusedAuth: Bool

    var body: some View {
        Group {
            if let result = rotatedResult {
                resultBody(result)
            } else {
                verifyBody
            }
        }
        .frame(width: 460)
        .activateSheetWindow()
        .onAppear {
            pasteboard.observeTermination()
            DispatchQueue.main.async { focusedAuth = true }
        }
        .onChange(of: method) { _, _ in
            authSecret = ""
            focusedAuth = true
        }
        .onChange(of: vm.screen) { _, screen in
            if screen != .unlocked { close() }
        }
        .onDisappear {
            pasteboard.stopObserving()
            pasteboard.clearIfUnchanged()
            clear()
        }
    }

    private var verifyBody: some View {
        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 4) {
                Text("Rotate Recovery Key").font(.title3.bold())
                Text("Generates a new one-time recovery key and invalidates the previous one.")
                    .font(.callout).foregroundStyle(.secondary)
            }
            .padding([.horizontal, .top], 20)

            Form {
                Section {
                    Picker("Verify with", selection: $method) {
                        ForEach(PasswordChangeMethod.allCases) { Text($0.label).tag($0) }
                    }
                    .pickerStyle(.segmented)
                    if method == .currentPassword {
                        SecureField("Current password", text: $authSecret)
                            .textContentType(.password)
                            .focused($focusedAuth)
                            .onSubmit { if canSubmit { submit() } }
                    } else {
                        SecureField("Current recovery key", text: $authSecret, prompt: Text("XXXX-XXXX-…"))
                            .focused($focusedAuth)
                            .onSubmit { if canSubmit { submit() } }
                    }
                } footer: {
                    Text("Your vault password and existing files remain unchanged. Make sure you are ready to store the new recovery key.")
                        .font(.caption).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .formStyle(.grouped)
            .disabled(submitting)

            HStack {
                if submitting {
                    ProgressView().controlSize(.small)
                    Text("Rotating recovery key…").font(.callout).foregroundStyle(.secondary)
                }
                Spacer()
                Button("Cancel", role: .cancel) { close() }
                    .keyboardShortcut(.cancelAction)
                Button("Rotate Recovery Key") { submit() }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canSubmit)
            }
            .padding([.horizontal, .bottom], 20)
        }
    }

    private func resultBody(_ result: InitVaultResult) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Label("Save your new recovery key", systemImage: "key.fill").font(.title3.bold())
            if result.isUnconfirmed {
                UnconfirmedVaultBanner(result: result)
            }
            Text("This key is shown only once and replaces any previous recovery key. Store it somewhere safe, away from this Mac.")
                .font(.callout)
                .foregroundStyle(.secondary)

            Text(result.recoveryKey)
                .font(.system(.body, design: .monospaced))
                .textSelection(.enabled)
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))

            Text("Vault ID: \(result.vaultID)")
                .font(.caption.monospaced())
                .foregroundStyle(.secondary)
                .textSelection(.enabled)

            Button {
                pasteboard.copy("\(result.recoveryKey)\nVault ID: \(result.vaultID)")
                copied = true
            } label: {
                Label(copied ? "Copied" : "Copy Recovery Key", systemImage: copied ? "checkmark" : "doc.on.doc")
            }

            Toggle("I have stored the new recovery key safely", isOn: $confirmed)

            HStack {
                Spacer()
                Button("Done") { close() }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!confirmed)
            }
        }
        .padding(20)
    }

    private var auth: PasswordChangeAuth {
        switch method {
        case .currentPassword: .currentPassword(authSecret)
        case .recoveryKey: .recoveryKey(authSecret)
        }
    }

    private var canSubmit: Bool {
        VaultViewModel.recoveryRotationProblem(auth: auth) == nil
            && !submitting && !vm.isBusy && vm.vaultState == .unlocked
    }

    private func submit() {
        guard canSubmit else { return }
        let captured = auth
        authSecret = ""
        submitting = true
        Task {
            let res = await vm.rotateRecoveryKey(auth: captured)
            submitting = false
            if let res {
                confirmed = false
                copied = false
                rotatedResult = res
            } else if vm.vaultState != .unlocked {
                close()
            } else {
                focusedAuth = true
            }
        }
    }

    private func close() {
        pasteboard.clearIfUnchanged()
        clear()
        dismiss()
    }

    private func clear() {
        authSecret = ""
        rotatedResult = nil
        confirmed = false
        copied = false
    }
}

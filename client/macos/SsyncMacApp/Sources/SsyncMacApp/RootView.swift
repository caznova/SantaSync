import SsyncMacCore
import SwiftUI

enum Page: Hashable {
    case main
    case settings
}

struct RootView: View {
    @EnvironmentObject private var vm: VaultViewModel
    @State private var page: Page = .main

    var body: some View {
        VStack(spacing: 0) {
            HeaderView(page: $page)
            Divider().opacity(0.6)
            MessagesView()
            Group {
                if let recovery = vm.pendingRecoveryKey {
                    RecoveryKeyView(result: recovery)
                        .padding(.horizontal, 14)
                        .padding(.vertical, 12)
                } else if page == .settings {
                    SettingsView(page: $page)
                } else {
                    Group {
                        switch vm.screen {
                        case .connecting:
                            VStack(spacing: 10) {
                                ProgressView()
                                Text("Starting sSync…")
                                    .font(.callout)
                                    .foregroundStyle(.secondary)
                            }
                            .frame(maxWidth: .infinity, minHeight: 180)
                        case .setup:
                            SetupView()
                        case .locked, .recoveryRequired:
                            LockedView()
                        case .unlocked:
                            DashboardView()
                        case .helperUnavailable(let message):
                            HelperUnavailableView(message: message)
                        }
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 12)
                }
            }
            Divider().opacity(0.6)
            FooterView()
        }
        .frame(width: 392)
        .background(.windowBackground)
        .activateMenuBarPopover()
        .animation(.easeInOut(duration: 0.16), value: vm.screen)
        .onChange(of: vm.screen) { _, newValue in
            // Lock always ends on the unlock page.
            if newValue == .locked || newValue == .recoveryRequired { page = .main }
            // Re-take key focus so the setup and unlock fields always accept typing.
            if newValue == .setup || newValue == .locked {
                WindowActivationCoordinator.shared.refreshMenuBarPopover()
            }
        }
    }
}

struct HeaderView: View {
    @EnvironmentObject private var vm: VaultViewModel
    @Environment(\.openWindow) private var openWindow
    @Binding var page: Page

    var body: some View {
        HStack(spacing: 10) {
            ZStack {
                RoundedRectangle(cornerRadius: 9, style: .continuous)
                    .fill(tint.opacity(0.14))
                    .frame(width: 34, height: 34)
                    .overlay(
                        RoundedRectangle(cornerRadius: 9, style: .continuous)
                            .strokeBorder(tint.opacity(0.25), lineWidth: 1)
                    )
                Image(systemName: vm.menuBarSymbol)
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(tint)
                    .symbolEffect(.rotate, isActive: vm.menuBarSymbol == "arrow.triangle.2.circlepath")
            }

            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text("sSync")
                        .font(.system(size: 14, weight: .semibold))
                    statusPill
                }
                Text(subtitle)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }

            Spacer(minLength: 6)

            if vm.screen == .unlocked && vm.isReadOnly {
                ReadOnlyBanner(compact: true)
            }
            if let busy = vm.busyAction {
                ProgressView()
                    .controlSize(.small)
                    .help(busy)
            }

            HStack(spacing: 4) {
                HeaderIconButton(
                    symbol: "macwindow",
                    help: "Open Vault Browser"
                ) {
                    openVaultBrowser(openWindow)
                }
                .accessibilityLabel("Open Vault Browser")
                .accessibilityIdentifier("open-vault-browser")

                HeaderIconButton(
                    symbol: page == .settings ? "chevron.left" : "gearshape",
                    active: page == .settings,
                    help: page == .settings ? "Back to Vault" : "Settings"
                ) {
                    page = page == .settings ? .main : .settings
                }
                .disabled(vm.pendingRecoveryKey != nil)
                .accessibilityLabel(page == .settings ? "Close Settings" : "Settings")
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 11)
        .background(.bar)
    }

    @ViewBuilder
    private var statusPill: some View {
        HStack(spacing: 4) {
            Circle()
                .fill(statusDotColor)
                .frame(width: 6, height: 6)
            Text(statusBadgeText)
                .font(.system(size: 10, weight: .medium))
                .foregroundStyle(.secondary)
        }
        .padding(.horizontal, 6)
        .padding(.vertical, 2)
        .background(Color.primary.opacity(0.05), in: Capsule())
    }

    private var statusDotColor: Color {
        switch vm.screen {
        case .unlocked:
            if vm.isServerOffline { return .orange }
            if vm.isSyncing { return .blue }
            return .green
        case .helperUnavailable, .recoveryRequired:
            return .orange
        case .connecting:
            return .blue
        case .setup, .locked:
            return .secondary
        }
    }

    private var statusBadgeText: String {
        switch vm.screen {
        case .connecting: "Starting"
        case .setup: "Setup"
        case .locked: "Locked"
        case .recoveryRequired: "Locked"
        case .unlocked:
            if vm.isServerOffline {
                "Offline"
            } else if vm.isSyncing {
                "Syncing"
            } else {
                "Unlocked"
            }
        case .helperUnavailable: "Stopped"
        }
    }

    private var tint: Color {
        switch vm.screen {
        case .unlocked:
            vm.isServerOffline ? .orange : (vm.isSyncing ? .blue : .green)
        case .helperUnavailable, .recoveryRequired:
            .orange
        default:
            .accentColor
        }
    }

    private var subtitle: String {
        switch vm.screen {
        case .connecting: "Connecting to background helper…"
        case .setup: "Connect or create an encrypted vault"
        case .locked:
            if let name = vm.status?.deviceName, !name.isEmpty {
                "End-to-end encrypted · \(name)"
            } else {
                "End-to-end encrypted vault"
            }
        case .recoveryRequired: "Pending staged changes"
        case .unlocked:
            if let host = vm.status?.serverURL.flatMap({ URL(string: $0)?.host }) {
                host
            } else {
                "Connected"
            }
        case .helperUnavailable: "Helper unavailable"
        }
    }
}

private struct HeaderIconButton: View {
    let symbol: String
    var active = false
    let help: String
    let action: () -> Void
    @State private var hovering = false

    var body: some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: 13, weight: .medium))
                .foregroundStyle(active ? Color.accentColor : .primary)
                .frame(width: 28, height: 28)
                .background(
                    active
                        ? Color.accentColor.opacity(0.14)
                        : (hovering ? Color.primary.opacity(0.08) : Color.primary.opacity(0.03)),
                    in: RoundedRectangle(cornerRadius: 7, style: .continuous)
                )
        }
        .buttonStyle(.plain)
        .onHover { hovering = $0 }
        .help(help)
    }
}

struct MessagesView: View {
    @EnvironmentObject private var vm: VaultViewModel

    var body: some View {
        if vm.currentError != nil || vm.infoMessage != nil {
            VStack(spacing: 6) {
                if let error = vm.currentError {
                    Banner(
                        text: error,
                        symbol: "exclamationmark.triangle.fill",
                        color: .red,
                        extraCount: max(0, vm.errorMessages.count - 1),
                        dismissAll: { vm.dismissAllErrors() },
                        dismiss: { vm.dismissError() }
                    )
                }
                if let info = vm.infoMessage {
                    Banner(text: info, symbol: "info.circle.fill", color: .blue) { vm.dismissInfo() }
                }
            }
            .padding(.horizontal, 14)
            .padding(.top, 10)
        }
    }
}

struct Banner: View {
    let text: String
    let symbol: String
    let color: Color
    var extraCount: Int = 0
    var dismissAll: (() -> Void)? = nil
    let dismiss: () -> Void

    var body: some View {
        HStack(alignment: .center, spacing: 8) {
            Image(systemName: symbol).foregroundStyle(color)
            Text(text)
                .font(.callout)
                .lineLimit(nil)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
            if extraCount > 0, let dismissAll {
                Button("Clear All", action: dismissAll)
                    .buttonStyle(.plain)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(color)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 3)
                    .background(color.opacity(0.14), in: Capsule())
                    .contentShape(Capsule())
                    .help("Dismiss all \(extraCount + 1) warnings")
            }
            Button(action: dismiss) {
                Image(systemName: "xmark.circle.fill")
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(.secondary)
                    .frame(width: 24, height: 24)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help("Dismiss")
            .accessibilityLabel("Dismiss")
        }
        .padding(.leading, 10)
        .padding(.trailing, 6)
        .padding(.vertical, 7)
        .background(color.opacity(0.1), in: RoundedRectangle(cornerRadius: 9, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 9, style: .continuous)
                .strokeBorder(color.opacity(0.22), lineWidth: 1)
        )
    }
}

struct HelperUnavailableView: View {
    @EnvironmentObject private var vm: VaultViewModel
    let message: String

    var body: some View {
        VStack(spacing: 12) {
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.system(size: 30))
                .foregroundStyle(.orange)
            Text("The sSync helper is not running")
                .font(.headline)
            Text(message)
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .textSelection(.enabled)
            Button("Restart Helper") { Task { await vm.start() } }
                .buttonStyle(.borderedProminent)
                .controlSize(.regular)
        }
        .padding(.vertical, 12)
        .frame(maxWidth: .infinity)
    }
}

struct FooterView: View {
    @EnvironmentObject private var vm: VaultViewModel

    var body: some View {
        HStack(spacing: 10) {
            HStack(spacing: 5) {
                Image(systemName: "lock.shield")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
                Text("Zero-knowledge E2EE")
                    .font(.caption)
                    .foregroundStyle(.tertiary)
            }
            Spacer()
            Button("Quit sSync") { NSApplication.shared.terminate(nil) }
                .buttonStyle(.plain)
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)
                .keyboardShortcut("q")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .background(.bar.opacity(0.6))
    }
}

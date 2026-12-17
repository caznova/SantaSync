import SsyncMacCore
import SwiftUI

/// Upload or download speed limit picker. Writes the preference and pushes both limits to the helper.
struct BandwidthLimitPicker: View {
    enum Direction { case upload, download }

    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var prefs: AppPreferences
    let direction: Direction
    var compact = false

    private var title: String { direction == .upload ? "Upload limit" : "Download limit" }

    private var selection: Binding<TransferBandwidthLimit> {
        Binding(
            get: {
                TransferBandwidthLimit(bps: direction == .upload ? prefs.maxUploadBps : prefs.maxDownloadBps)
            },
            set: { new in
                let up = direction == .upload ? new.bytesPerSecond : prefs.maxUploadBps
                let down = direction == .download ? new.bytesPerSecond : prefs.maxDownloadBps
                Task { await vm.applyTransferLimits(uploadBps: up, downloadBps: down) }
            })
    }

    var body: some View {
        if compact {
            HStack {
                Text(title)
                Spacer()
                picker.labelsHidden().fixedSize()
            }
        } else {
            picker
        }
    }

    private var picker: some View {
        Picker(title, selection: selection) {
            ForEach(TransferBandwidthLimit.allCases) { Text($0.label).tag($0) }
        }
        .help(
            direction == .upload
                ? "Caps how fast sSync sends files to the server."
                : "Caps how fast sSync fetches files from the server.")
    }
}

/// "Open sSync at Login" (SMAppService). Only works when sSync runs from its .app bundle.
struct LaunchAtLoginToggle: View {
    @EnvironmentObject private var vm: VaultViewModel

    var body: some View {
        Toggle(
            "Open sSync at Login",
            isOn: Binding(get: { vm.launchAtLoginEnabled }, set: { vm.setLaunchAtLogin($0) })
        )
        .onAppear { vm.refreshLaunchAtLogin() }
    }
}

/// What the server reports about its storage and health (`server_stats`).
struct ServerStatsRows: View {
    @EnvironmentObject private var vm: VaultViewModel

    var body: some View {
        if vm.vaultState != .unlocked {
            Text("Unlock the vault to see server storage.").foregroundStyle(.secondary)
        } else if let s = vm.serverStats {
            if let live = s.healthLive {
                LabeledContent("Health") {
                    Label(live ? "Live" : "Degraded", systemImage: live ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                        .foregroundStyle(live ? .green : .orange)
                }
            }
            if let fraction = s.diskUsedFraction, let total = s.diskTotalBytes {
                VStack(alignment: .leading, spacing: 4) {
                    ProgressView(value: fraction)
                        .tint(s.diskWarning == true ? .orange : .accentColor)
                    Text(
                        "\(UserMessages.bytes(s.diskFreeBytes ?? 0)) free of \(UserMessages.bytes(total)) on the server disk"
                    )
                    .font(.caption).foregroundStyle(.secondary).monospacedDigit()
                }
                .padding(.vertical, 2)
            }
            if s.diskWarning == true {
                Label("The server disk is nearly full.", systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
            }
            value("Vault data", "\(UserMessages.bytes(s.blobBytes)) in \(s.blobCount.formatted()) blobs")
            value("Change log", "\(UserMessages.bytes(s.logBytes)) · seq \(s.logHead.formatted())")
            value("Last integrity check", s.lastScrub.map(UserMessages.date) ?? "Never")
            if let bad = s.scrubCorruptCount, bad > 0 {
                Label("\(bad.formatted()) damaged blobs found", systemImage: "exclamationmark.octagon.fill")
                    .foregroundStyle(.red)
            }
            if let polls = s.waitingPolls { value("Waiting sync polls", polls.formatted()) }
            if let ops = s.ops { ServerOpsRows(ops: ops) }
            if !s.serverVersion.isEmpty { value("Server version", "\(s.serverVersion) (protocol \(s.protocol))") }
        } else if let error = vm.serverStatsError {
            Label(error, systemImage: "wifi.exclamationmark").foregroundStyle(.secondary)
        } else {
            LabeledContent("Server") { ProgressView().controlSize(.small) }
        }
        if vm.vaultState == .unlocked {
            HStack {
                if vm.isServerOffline { OfflineBadge().font(.callout) }
                Spacer()
                if vm.isLoadingServerStats { ProgressView().controlSize(.small) }
                Button("Refresh") { Task { await vm.refreshServerStats() } }
                    .disabled(vm.isLoadingServerStats)
            }
        }
    }

    private func value(_ title: String, _ text: String) -> some View {
        LabeledContent(title) {
            Text(text).monospacedDigit().foregroundStyle(.secondary).textSelection(.enabled)
        }
    }
}

/// Operator counters reported in `server_stats.ops` (newer servers only).
struct ServerOpsRows: View {
    let ops: ServerOpsStats

    var body: some View {
        LabeledContent("Server disk state") {
            Label(diskStateLabel, systemImage: ops.diskNeedsAttention ? "exclamationmark.triangle.fill" : "internaldrive")
                .foregroundStyle(ops.diskNeedsAttention ? .orange : .secondary)
        }
        if let available = ops.diskAvailableBytes {
            value("Disk available", "\(UserMessages.bytes(available)) · warns below \(UserMessages.bytes(ops.diskWarningBytes))")
        } else if ops.diskWarningBytes > 0 {
            value("Disk warning threshold", UserMessages.bytes(ops.diskWarningBytes))
        }
        if let age = ops.diskSampleAgeS { value("Disk sample age", "\(age.formatted()) s") }
        value(
            "Active uploads",
            ops.uploadLimit.map { "\(ops.activeUploads.formatted()) of \($0.formatted())" } ?? ops.activeUploads.formatted())
        value("Rate-limited requests", ops.rateRejectionsTotal.formatted())
        value("Rejected uploads", ops.uploadRejectionsTotal.formatted())
        if ops.auditDroppedTotal > 0 {
            LabeledContent("Dropped audit events") {
                Text(ops.auditDroppedTotal.formatted()).monospacedDigit().foregroundStyle(.orange)
            }
        } else {
            value("Dropped audit events", "0")
        }
        value("Integrity scrub", ops.scrubEnabled ? "Enabled" : "Disabled")
    }

    private var diskStateLabel: String {
        switch ops.diskState {
        case "ok": "OK"
        case "warning", "low": "Low space"
        case "critical", "full": "Critical"
        case "unknown": "Unknown"
        default: ops.diskState.capitalized
        }
    }

    private func value(_ title: String, _ text: String) -> some View {
        LabeledContent(title) {
            Text(text).monospacedDigit().foregroundStyle(.secondary).textSelection(.enabled)
        }
    }
}

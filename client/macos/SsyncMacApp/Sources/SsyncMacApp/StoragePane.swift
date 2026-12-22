import AppKit
import SsyncMacCore
import SwiftUI

struct StoragePane: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var prefs: AppPreferences
    @EnvironmentObject private var explorer: ExplorerUIState
    @State private var confirmForget = false
    @State private var confirmDeclare = false
    @State private var confirmSweep = false
    @State private var confirmForgetPending: GcPendingSnapshot?

    var body: some View {
        Form {
            Section("Finder Mount") {
                LabeledContent("Mount point") {
                    HStack {
                        Text(prefs.displayMountPath).font(.callout.monospaced())
                            .lineLimit(1).truncationMode(.middle)
                        Button("Choose…") { MountPathPanel.choose(prefs) }
                        Button("Default") { prefs.mountPath = AppPreferences.defaultMountPath }
                            .disabled(prefs.expandedMountPath == AppPreferences.defaultMountPath)
                    }
                }
                MountModePicker()
                HStack {
                    Label(mountStatus, systemImage: vm.isMounted ? "checkmark.circle.fill" : "circle")
                        .foregroundStyle(vm.isMounted ? .primary : .secondary)
                    Spacer()
                    if vm.isMounted { RemountButton() }
                    Button(vm.isMounted ? "Unmount" : "Mount") { Task { await vm.toggleMount() } }
                }
                .disabled(vm.isBusy)
            }

            Section("On This Mac") {
                if let s = vm.storage {
                    StorageBar(stats: s).padding(.vertical, 4)
                    row("Pinned", s.pinnedBytes)
                    row("Cache", s.cacheBytes)
                    row("Thumbnails", s.thumbBytes)
                    row("Index", s.indexBytes)
                    LabeledContent("Total") {
                        Text(UserMessages.bytes(s.totalBytes)).monospacedDigit().fontWeight(.medium)
                    }
                } else {
                    LabeledContent("Local data") { ProgressView().controlSize(.small) }
                }
                LabeledContent("Free space on this Mac") {
                    Text(browser.freeBytes.map(UserMessages.bytes) ?? "—").monospacedDigit()
                }
            }

            Section("On Server") {
                ServerStatsRows()
                if let stats = vm.serverStats, let quota = stats.quotaBytes {
                    VStack(alignment: .leading, spacing: 4) {
                        ProgressView(value: stats.quotaUsedFraction ?? 0)
                            .tint((stats.quotaUsedFraction ?? 0) > 0.9 ? .red : .blue)
                        Text("\(UserMessages.bytes(stats.usedBytes ?? 0)) of \(UserMessages.bytes(quota)) used")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    .padding(.vertical, 2)
                }
                LabeledContent("Last Sync") {
                    Text(lastSyncText).monospacedDigit()
                }
            }

            if vm.isReadOnly {
                Section { ReadOnlyBanner() }
            }

            if let features = vm.maintenanceFeatures, features.offersCheckpoint {
                CheckpointSection()
            }
            // A frozen declaration stays visible even if the server stopped advertising GC.
            if vm.maintenanceFeatures?.offersGcPlan == true || vm.gcPending != nil || vm.gcPendingUnavailable {
                GcPlanSection(
                    confirmDeclare: $confirmDeclare,
                    confirmForgetPending: $confirmForgetPending)
            }
            if vm.maintenanceFeatures?.offersManagedSweep == true || !vm.managedPending.isEmpty {
                ManagedSweepSection(confirmSweep: $confirmSweep)
            }

            Section {
                BandwidthLimitPicker(direction: .upload)
                BandwidthLimitPicker(direction: .download)
                LaunchAtLoginToggle()
            } header: {
                Text("Transfers")
            } footer: {
                Text("Limits apply to uploads, downloads and exports. Open at Login starts sSync in the menu bar; the vault stays locked until you unlock it.")
                    .font(.caption).foregroundStyle(.secondary)
            }

            Section {
                VersionHistoryLimitControl(compact: true)
            } header: {
                Text("Version History & Trash")
            } footer: {
                Text("Caps how many past versions are shown when viewing Version History or Deleted History (including items emptied from Trash). Default is 5.")
                    .font(.caption).foregroundStyle(.secondary)
            }

            Section {
                SpaceReservePicker()
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Clear Cache")
                        Text("Removes downloaded files and thumbnails that no pin keeps. Pinned files stay.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Clear Cache") { Task { await browser.clearCache() } }
                        .disabled(vm.isBusy)
                }
            } header: {
                Text("Space")
            } footer: {
                Text(reserveFooter).font(.caption).foregroundStyle(.secondary)
            }

            Section("Vault Security") {
                VaultPasswordRow(isPresented: $explorer.changePasswordPresented)
                VaultRecoveryKeyRow(isPresented: $explorer.rotateRecoveryKeyPresented)
            }

            Section("Server") {
                ChangeServerForm(style: .inline)
            }

            Section {
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Forget Local Vault")
                            Text("Removes everything sSync keeps on this Mac. Files on the server are not touched.")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button("Forget Local Vault…", role: .destructive) {
                            withAnimation(.easeInOut(duration: 0.15)) {
                                confirmForget = true
                            }
                        }
                        .disabled(vm.isBusy || confirmForget)
                    }

                    if confirmForget {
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
                                        confirmForget = false
                                    }
                                }
                                .buttonStyle(.bordered)
                                .disabled(vm.isBusy)
                                Spacer()
                                Button(role: .destructive) {
                                    confirmForget = false
                                    Task { await vm.resetLocalVault() }
                                } label: {
                                    Text("Remove Local Vault Data")
                                        .fontWeight(.semibold)
                                }
                                .buttonStyle(.borderedProminent)
                                .tint(.red)
                                .disabled(vm.isBusy)
                            }
                        }
                        .padding(10)
                        .background(Color.red.opacity(0.08), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .strokeBorder(Color.red.opacity(0.28), lineWidth: 1)
                        )
                    }
                }
            }
        }
        .formStyle(.grouped)
        .navigationTitle("Storage & Server")
        .task {
            await vm.refreshStorage()
            await vm.refreshServerStats()
        }
        .confirmationDialog("Declare the current live set?", isPresented: $confirmDeclare, titleVisibility: .visible) {
            // The dialog can outlive the state it was opened on; the view model checks again after the tap.
            Button("Declare") { Task { await vm.gcDeclare() } }
                .disabled(!vm.canDeclareGc)
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(GcDeclareCopy.message(vm.gcPreview?.liveIds ?? 0))
        }
        .confirmationDialog("Forget the pending declaration?", isPresented: Binding(
            get: { confirmForgetPending != nil }, set: { if !$0 { confirmForgetPending = nil } }),
            titleVisibility: .visible, presenting: confirmForgetPending) { snapshot in
            Button("Forget on This Mac", role: .destructive) { Task { await vm.forgetGcDeclaration(snapshot) } }
                .disabled(vm.gcPending != snapshot)
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text(GcPendingCopy.forgetMessage)
        }
        .sheet(isPresented: Binding(
            get: { vm.gcMismatch != nil }, set: { if !$0 { vm.cancelGcMismatchReview() } }
        )) {
            if let record = vm.gcMismatch {
                GcMismatchReview(record: record)
            }
        }
        .alert("Reclaim server storage?", isPresented: $confirmSweep, presenting: vm.managedPreview) { preview in
            Button("Reclaim", role: .destructive) { Task { await vm.confirmManagedSweep() } }
                .disabled(vm.isManagedBusy || vm.isReadOnly)
            Button("Cancel", role: .cancel) {}
        } message: { preview in
            Text(SweepCopy.confirmMessage(preview))
        }
    }

    private var mountStatus: String {
        guard vm.isMounted else { return "Not mounted" }
        let mode = vm.status?.mountMode.map { " as \($0.label)" } ?? ""
        return "Mounted\(mode) at \(vm.displayMountPath)"
    }

    private var reserveFooter: String {
        let base =
            "sSync never downloads below this free space. When space runs short it removes older cache first; pinned files are never removed automatically."
        if let enforced = browser.enforcedReserveBytes, enforced != browser.preferences.minFreeBytes {
            return base + " The helper currently enforces \(UserMessages.bytes(enforced))."
        }
        return base
    }

    private var lastSyncText: String {
        guard let date = vm.status?.lastSync else { return "Never" }
        return date.formatted(date: .abbreviated, time: .shortened)
    }

    private func row(_ title: String, _ bytes: UInt64) -> some View {
        LabeledContent(title) {
            Text(UserMessages.bytes(bytes)).monospacedDigit().foregroundStyle(.secondary)
        }
    }
}

/// Encrypted checkpoint publication and first-sync trust; shown when the server offers checkpoints.
struct CheckpointSection: View {
    @EnvironmentObject private var vm: VaultViewModel

    var body: some View {
        Section {
            VStack(alignment: .leading, spacing: 4) {
                Text("Encrypted checkpoint").font(.callout.weight(.medium))
                Text("Saves the current vault state on the server so a new device can finish its first sync faster. Every sync still verifies the whole history from the beginning; a checkpoint is a hint, never a backup.")
                    .font(.caption).foregroundStyle(.secondary)
                if let max = vm.maintenanceFeatures?.maxCheckpointBytes {
                    LabeledContent("Largest checkpoint accepted") {
                        Text(UserMessages.bytes(max)).monospacedDigit()
                    }
                }
                if let seq = vm.checkpointSeq {
                    LabeledContent("Published at sequence") {
                        Text(String(seq)).monospacedDigit()
                    }
                }
                if let note = vm.checkpointNote {
                    Text(note).font(.caption).foregroundStyle(.red)
                }
                Button("Publish Checkpoint") { Task { await vm.publishCheckpoint() } }
                    .disabled(vm.isBusy || vm.isReadOnly)
                    .help(vm.isReadOnly ? ReadOnlyCopy.help : "Publish the encrypted checkpoint at the verified head")
            }
            VStack(alignment: .leading, spacing: 4) {
                Text("First-sync trust").font(.callout.weight(.medium))
                Text("A checkpoint is another device's claim about the vault's history. Without consent below, a first sync always reads the whole log from the beginning.")
                    .font(.caption).foregroundStyle(.secondary)
                Toggle("Use a published checkpoint on first sync", isOn: Binding(
                    get: { vm.checkpointTrust },
                    set: { allow in Task { await vm.setCheckpointTrust(allow) } }
                ))
                Text("Consent lasts for this session only and is reset when you lock the vault.")
                    .font(.caption).foregroundStyle(.secondary)
            }
        } header: {
            Text("Server Checkpoint")
        }
    }
}

/// Plan-only GC: tell the server which uploads the log still uses. Never deletes anything.
struct GcPlanSection: View {
    @EnvironmentObject private var vm: VaultViewModel
    @Binding var confirmDeclare: Bool
    @Binding var confirmForgetPending: GcPendingSnapshot?

    var body: some View {
        Section {
            Text("Tells the server which files the current log still uses, so it can report unused uploads. A declaration never deletes anything and never reclaims space by itself.")
                .font(.caption).foregroundStyle(.secondary)
            if let p = vm.gcPreview {
                LabeledContent("Live files in the current log") {
                    Text(p.liveIds.formatted()).monospacedDigit()
                }
                LabeledContent("At sequence") { Text(p.cursor.formatted()).monospacedDigit() }
                Button("Declare Current Live Set…") { confirmDeclare = true }
                    .disabled(!vm.canDeclareGc)
                    .help(
                        vm.isReadOnly ? ReadOnlyCopy.help
                            : vm.gcPending != nil ? GcPendingCopy.declareBlockedHelp
                            : vm.gcActionsUnavailable ? GcPendingCopy.actionsUnavailableHelp
                            : "Send the declaration after a confirmation")
            } else {
                Button("Preview Live Files") { Task { await vm.gcPreview() } }
                    .disabled(vm.isBusy)
            }
            if let r = vm.gcReport {
                // A completed report is settled: it carries no action. Only a pending snapshot does.
                GcDeclareReportRows(report: r)
            }
            if vm.gcActionsUnavailable {
                Text(GcPendingCopy.actionsUnavailable).font(.caption).foregroundStyle(.red)
            }
            if vm.gcPendingUnavailable {
                Text("Pending declaration state unavailable. Refresh before retrying or forgetting a declaration.")
                    .font(.caption).foregroundStyle(.red)
                Button("Refresh Pending State") { Task { await vm.refreshGcPending() } }
                    .accessibilityIdentifier("gc-pending-refresh")
            }
            if let pending = vm.gcPending {
                GcPendingRows(pending: pending)
                HStack {
                    Button("Retry Pending Declaration") { Task { await vm.retryGcDeclaration(pending) } }
                        .disabled(vm.isBusy || vm.isReadOnly)
                        .help(vm.isReadOnly ? ReadOnlyCopy.help : GcPendingCopy.retryHelp)
                    Button("Forget on This Mac…", role: .destructive) { confirmForgetPending = pending }
                        .disabled(vm.isBusy)
                        .help(GcPendingCopy.forgetHelp)
                }
                Button("Inspect for Header Mismatch...") { Task { await vm.inspectGcMismatch() } }
                    .accessibilityIdentifier("gc-mismatch-inspect")
                    .disabled(!vm.canInspectGcMismatch)
                    .help("Check whether this helper can verify that the pending record is eligible for local recovery")
            }
            if let note = vm.gcNote {
                Text(note).font(.caption).foregroundStyle(.red)
            }
        } header: {
            Text("Server Space Report")
        } footer: {
            if vm.maintenanceFeatures?.gc == "sweep" {
                Text("This server can also reclaim space with a sealed sweep; see Managed Sweep below.")
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
    }
}

/// Show the exact identity being authorized, but not the in-memory confirmation nonce.
private struct GcMismatchReview: View {
    @EnvironmentObject private var vm: VaultViewModel
    let record: GcMismatchedRecord

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Clear this mismatched declaration?").font(.headline)
            Text("The helper verified this local record, but its frozen header does not match the current vault header. Clearing removes only this pending record on this Mac. It does not contact the server, abort a plan, delete files, or start a new declaration.")
            Grid(alignment: .leading, horizontalSpacing: 14, verticalSpacing: 8) {
                row("Scope", record.scope)
                row("Generation", record.generation)
                row("Request ID", record.requestID)
                row("Manifest", record.manifest)
                row("Frozen sequence", String(record.head))
                row("Recorded header hash", record.recordedVaultEtag)
                row("Current header hash", record.currentVaultEtag)
                row("Record fingerprint", record.fingerprint)
            }
            Text("A plan the server already holds may remain busy until it expires. Any new declaration is a separate action.")
                .font(.callout).foregroundStyle(.secondary)
            HStack {
                Spacer()
                Button("Cancel") { vm.cancelGcMismatchReview() }
                    .keyboardShortcut(.cancelAction)
                    .accessibilityIdentifier("gc-mismatch-cancel")
                Button("Clear This Record on This Mac", role: .destructive) {
                    Task { await vm.recoverGcMismatch(record) }
                }
                .accessibilityIdentifier("gc-mismatch-clear")
                .disabled(vm.gcMismatch != record || !vm.canInspectGcMismatch)
            }
        }
        .padding(24)
        .frame(width: 660)
    }

    private func row(_ label: String, _ value: String) -> some View {
        GridRow {
            Text(label)
            Text(value).font(.caption.monospaced()).textSelection(.enabled)
        }
    }
}

/// Core's frozen, unsettled declaration. Identity fields are shortened for display only; the full snapshot
/// stays in the view model and is handed back verbatim.
struct GcPendingRows: View {
    let pending: GcPendingSnapshot
    var body: some View {
        LabeledContent("Pending declaration") {
            Text(GcDeclareReportRows.short(pending.manifest)).font(.caption.monospaced()).textSelection(.enabled)
        }
        LabeledContent("Frozen at sequence") { Text(pending.head.formatted()).monospacedDigit() }
        Text(GcPendingCopy.explanation).font(.caption).foregroundStyle(.secondary)
    }
}

/// The full `gc_declare` breakdown.
struct GcDeclareReportRows: View {
    let report: GcDeclareResult

    var body: some View {
        if let state = report.state { row("Plan state", state.replacingOccurrences(of: "_", with: " ")) }
        if let plan = report.plan, !plan.isEmpty { row("Plan", Self.short(plan)) }
        if let head = report.head { row("Declared at sequence", head.formatted()) }
        if let epoch = report.epoch { row("Epoch", epoch.formatted()) }
        row("Declared files", (report.declaredIds ?? 0).formatted())
        row("Report pages", (report.pages ?? 0).formatted())
        if let digest = report.digest, !digest.isEmpty { row("Digest", Self.short(digest)) }
        if let m = report.manifestDigest, !m.isEmpty { row("Manifest digest", Self.short(m)) }
        row(
            "Unused uploads",
            "\((report.candidateCount ?? 0).formatted()) · \(UserMessages.bytes(report.candidateBytes ?? 0))"
                + (report.candidatesTruncated == true ? " (list truncated)" : ""))
        if let marked = report.markedIds { row("Marked files", marked.formatted()) }
        if let d = report.notBeforeDate { row("Grace period ends", UserMessages.date(d)) }
        if let d = report.expiresDate { row("Plan expires", UserMessages.date(d)) }
        LabeledContent("Sweepable") {
            Text(sweepableText)
                .foregroundStyle(report.sweepable == true ? .green : .secondary)
                .textSelection(.enabled)
        }
        if let candidates = report.candidates, !candidates.isEmpty {
            DisclosureGroup("Unused uploads (\(candidates.count.formatted()) shown)") {
                ForEach(candidates.prefix(50)) { c in
                    LabeledContent(Self.short(c.id)) {
                        Text(UserMessages.bytes(c.bytes)).monospacedDigit().foregroundStyle(.secondary)
                    }
                    .font(.caption.monospaced())
                }
                if candidates.count > 50 {
                    Text("\((candidates.count - 50).formatted()) more not listed.").font(.caption).foregroundStyle(.secondary)
                }
            }
        }
    }

    private var sweepableText: String {
        let base = report.sweepable == true ? "Yes" : "No"
        guard let reason = report.reason, !reason.isEmpty else { return base }
        return "\(base) (\(reason.replacingOccurrences(of: "_", with: " ")))"
    }

    static func short(_ s: String) -> String { s.count > 16 ? String(s.prefix(16)) + "…" : s }

    private func row(_ title: String, _ text: String) -> some View {
        LabeledContent(title) {
            Text(text).monospacedDigit().foregroundStyle(.secondary).textSelection(.enabled)
        }
    }
}

/// Managed §11 sweep: seal to look (reclaims nothing), then confirm that one seal.
struct ManagedSweepSection: View {
    @EnvironmentObject private var vm: VaultViewModel
    @Binding var confirmSweep: Bool

    var body: some View {
        Section {
            Text(SweepCopy.note).font(.caption).foregroundStyle(.secondary)
            if !vm.managedPending.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Label(
                        "\(UserMessages.count(UInt64(vm.managedPending.count), "pending sweep")) will resume",
                        systemImage: "clock.arrow.circlepath"
                    )
                    .foregroundStyle(.orange)
                    ForEach(vm.managedPending) { item in
                        Text("\(GcDeclareReportRows.short(item.manifest)) · \(UserMessages.date(item.created))")
                            .font(.caption.monospaced()).foregroundStyle(.secondary)
                    }
                }
            }
            if let p = vm.managedPreview {
                LabeledContent("Sealed entries") { Text(p.entryList.count.formatted()).monospacedDigit() }
                LabeledContent("Declared bytes") {
                    Text(UserMessages.bytes(p.declaredBytes)).monospacedDigit().fontWeight(.medium)
                }
                if let d = p.sealedDate { LabeledContent("Sealed at") { Text(UserMessages.date(d)) } }
                if let m = p.manifest {
                    LabeledContent("Manifest") {
                        Text(GcDeclareReportRows.short(m)).font(.caption.monospaced()).textSelection(.enabled)
                    }
                }
                if !p.entryList.isEmpty {
                    DisclosureGroup("Entries") {
                        ForEach(p.entryList.prefix(50)) { e in
                            HStack {
                                Text(GcDeclareReportRows.short(e.id)).font(.caption.monospaced())
                                Spacer()
                                Text("gen \(e.generation) · \(e.state) · \(UserMessages.bytes(e.length))")
                                    .font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                            }
                        }
                        if p.entryList.count > 50 {
                            Text("\((p.entryList.count - 50).formatted()) more not listed.")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
                Text(SweepCopy.caveat).font(.caption).foregroundStyle(.secondary)
                HStack {
                    Button(vm.isManagedBusy ? "Reclaiming…" : "Confirm Sweep…") { confirmSweep = true }
                        .buttonStyle(.borderedProminent)
                        .disabled(vm.isManagedBusy || vm.isReadOnly || p.entryList.isEmpty)
                        .help(vm.isReadOnly ? ReadOnlyCopy.help : "Reclaim exactly this sealed manifest")
                    Button("Seal Again") { Task { await vm.previewManagedSweep() } }
                        .disabled(vm.isManagedBusy || vm.isReadOnly)
                    Spacer()
                    Button("Cancel Sweep") { Task { await vm.cancelManagedSweep() } }
                        .disabled(vm.isManagedBusy)
                }
            } else {
                HStack {
                    Button("Load Sealed Manifest") { Task { await vm.previewManagedSweep() } }
                        .disabled(vm.isManagedBusy || vm.isReadOnly)
                        .help(vm.isReadOnly ? ReadOnlyCopy.help : "Seal the eligible set to look at it; reclaims nothing")
                    if !vm.managedPending.isEmpty {
                        Button("Cancel Pending Sweep") { Task { await vm.cancelManagedSweep() } }
                            .disabled(vm.isManagedBusy)
                    }
                    Spacer()
                    if vm.isManagedBusy { ProgressView().controlSize(.small) }
                }
            }
            if let note = vm.managedNote {
                Text(note).font(.caption).foregroundStyle(.orange)
            }
            if let r = vm.managedReceipt {
                VStack(alignment: .leading, spacing: 3) {
                    Label(SweepCopy.receiptSummary(r), systemImage: "checkmark.seal.fill")
                        .foregroundStyle(.green)
                    Text(SweepCopy.receiptPhysical).font(.caption).foregroundStyle(.secondary)
                    Text("At \(UserMessages.date(r.reclaimedDate)) · request \(GcDeclareReportRows.short(r.request))")
                        .font(.caption.monospaced()).foregroundStyle(.secondary).textSelection(.enabled)
                }
            }
        } header: {
            Text("Managed Sweep")
        }
    }
}

enum SweepCopy {
    static let note =
        "Seal the eligible set to look at it — sealing reclaims nothing. Then confirm that one seal to let the server reclaim its storage."
    static let caveat =
        "Declared bytes are the logical sizes listed in the sealed manifest. The physical space the server frees can be smaller (shared or already-compacted storage) and is not reported."
    /// The receipt's byte figure is declared (logical) data, never physical space freed.
    static let receiptPhysical = "Physical space freed on the server is not reported."

    static func receiptSummary(_ r: ManagedSweepReceipt) -> String {
        "Reclaimed \(UserMessages.count(UInt64(r.entries.count), "entry", "entries")) covering \(UserMessages.bytes(r.reclaimedBytes)) of declared (logical) data"
    }

    static func confirmMessage(_ p: ManagedSweepPreview) -> String {
        "The server will permanently reclaim \(UserMessages.count(UInt64(p.entryList.count), "entry", "entries")) covering \(UserMessages.bytes(p.declaredBytes)) of declared (logical) data. The physical space freed may be smaller and is not reported. This cannot be undone."
    }
}

enum ReadOnlyCopy {
    static let help = "This server token is read-only."
    static let banner =
        "Read-only token: browsing, search, preview, export, pins and sync work; uploads, folder changes, password changes and server maintenance are disabled."
}

/// Shown wherever write actions are disabled because the server token is read-only.
struct ReadOnlyBanner: View {
    var compact = false

    var body: some View {
        if compact {
            Label("Read-only", systemImage: "lock.doc")
                .font(.caption.weight(.medium))
                .padding(.horizontal, 6).padding(.vertical, 2)
                .background(Color.orange.opacity(0.15), in: Capsule())
                .foregroundStyle(.orange)
                .help(ReadOnlyCopy.banner)
        } else {
            HStack(alignment: .top, spacing: 8) {
                Image(systemName: "lock.doc.fill").foregroundStyle(.orange)
                Text(ReadOnlyCopy.banner).font(.callout).lineLimit(nil)
                Spacer(minLength: 0)
            }
            .padding(8)
            .background(Color.orange.opacity(0.1), in: RoundedRectangle(cornerRadius: 8))
            .accessibilityElement(children: .combine)
        }
    }
}

enum GcDeclareCopy {
    static func message(_ liveIds: UInt64) -> String {
        "The server will record that \(liveIds) files in the current log are still in use. The declaration covers the current sequence only; it deletes nothing and reclaims no space. The report it returns is display-only."
    }
}

enum GcPendingCopy {
    static let explanation =
        "This declaration is pending on this Mac. The request may have reached the server, and a plan may remain there until it expires. Retrying uses the same declaration; it never creates a new one."
    static let retryHelp = "Resend exactly this frozen declaration"
    static let declareBlockedHelp = "Retry or forget the pending declaration before declaring again"
    static let forgetHelp = "Clear the frozen declaration on this Mac only"
    static let actionsUnavailable =
        "GC declaration is unavailable: this sSync helper does not answer the GC action contract this app requires (it may be an older or replaced helper). Declaring and discarding a stale declaration stay disabled; retry and forget still compare the exact snapshot."
    static let actionsUnavailableHelp = "Unavailable with this sSync helper"
    static let forgetMessage =
        "This clears the frozen declaration on this Mac only. Nothing is sent to the server and nothing is deleted. A plan the server already holds stays until it expires there, so a new declaration may be refused as busy until then."
}

enum ForgetCopy {
    static let message =
        "This removes from this Mac: the local index, cached and pinned files, thumbnails, uploads not yet sent, the server settings and the saved Touch ID session. Files already on the server are not touched; you can join the vault again with its password."
}

/// Edits the server address, token and device name while unlocked (`update_connection`). Local data stays.
struct ChangeServerForm: View {
    enum Style { case inline, sheet }

    @EnvironmentObject private var vm: VaultViewModel
    let style: Style
    var onDone: (() -> Void)?

    @State private var url = ""
    @State private var token = ""
    @State private var deviceName = ""
    @State private var showInsecureAlert = false
    @State private var loaded = false

    var body: some View {
        Group {
            LabeledContent("Current server") {
                Text(vm.status?.serverURL ?? "—").font(.callout.monospaced()).textSelection(.enabled)
                    .foregroundStyle(.secondary)
            }
            TextField("Server URL", text: $url, prompt: Text("https://ssync.example.net"))
                .autocorrectionDisabled()
                .textContentType(.URL)
            HStack {
                SecureField("Bearer token", text: $token, prompt: Text("New or current token"))
                Button("Load Token File…") { if let t = TokenFile.load(vm: vm) { token = t } }
            }
            TextField("Device name", text: $deviceName)
                .autocorrectionDisabled()
            HStack {
                Text("Local files, pins and cache are kept.").font(.caption).foregroundStyle(.secondary)
                Spacer()
                if style == .sheet {
                    Button("Cancel", role: .cancel) { onDone?() }
                        .keyboardShortcut(.cancelAction)
                }
                Button(style == .sheet ? "Save" : "Update Server") { submit() }
                    .keyboardShortcut(style == .sheet ? .defaultAction : nil)
                    .disabled(!canSubmit)
            }
        }
        .onAppear(perform: load)
        .alert("Unencrypted connection", isPresented: $showInsecureAlert) {
            Button("Use HTTP Anyway", role: .destructive) { send() }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(InsecureCopy.message)
        }
    }

    private var canSubmit: Bool {
        vm.screen == .unlocked && !vm.isBusy && ServerAddress.isValid(url)
            && !token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !deviceName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private func load() {
        guard !loaded else { return }
        loaded = true
        url = vm.status?.serverURL ?? "https://"
        deviceName = vm.status?.deviceName ?? (Host.current().localizedName ?? "Mac")
    }

    private func submit() {
        if ServerAddress.isInsecure(url) {
            showInsecureAlert = true
        } else {
            send()
        }
    }

    private func send() {
        let (u, t, d) = (ServerAddress.normalize(url), token, deviceName)
        Task {
            if await vm.updateConnection(url: u, token: t, deviceName: d) {
                token = ""
                url = vm.status?.serverURL ?? u
                onDone?()
            }
        }
    }
}

/// Sheet wrapper for Settings and the menu bar.
struct ChangeServerSheet: View {
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 4) {
                Text("Change Server / Token").font(.title3.bold())
                Text("Point this Mac at a new address or rotate its bearer token without removing local data.")
                    .font(.callout).foregroundStyle(.secondary)
            }
            .padding([.horizontal, .top], 20)
            Form { ChangeServerForm(style: .sheet) { dismiss() } }
                .formStyle(.grouped)
        }
        .frame(width: 480)
        .activateSheetWindow()
    }
}

enum InsecureCopy {
    static let message =
        "This address uses http://. The token and the traffic pattern are visible on the network unless a private tunnel such as Tailscale carries it."
}

@MainActor
enum TokenFile {
    /// Asks for a small text file holding the token and returns its trimmed contents.
    static func load(vm: VaultViewModel) -> String? {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.message = "Choose the file that holds the bearer token"
        WindowActivationCoordinator.shared.activateApp()
        guard panel.runModal() == .OK, let url = panel.url else { return nil }
        guard let size = try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize, size <= 64 * 1024,
            let text = try? String(contentsOf: url, encoding: .utf8)
        else {
            vm.showError("The token file could not be read. Choose a small text file that holds only the token.")
            return nil
        }
        return text.trimmingCharacters(in: .whitespacesAndNewlines)
    }
}

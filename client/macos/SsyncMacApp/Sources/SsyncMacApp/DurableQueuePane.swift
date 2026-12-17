import AppKit
import SsyncMacCore
import SwiftUI

struct DurableQueuePane: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var preferences: AppPreferences
    @State private var settling: Set<UInt64> = []
    @State private var editingSchedule = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Button("Queue Files...") { selectFiles() }
                        .disabled(vm.isReadOnly)
                    TimelineView(.periodic(from: .now, by: 1)) { _ in
                        let remaining = vm.uploadRetryAfterMs
                        Button(remaining > 0 ? "Retry in \(UserMessages.retryDelay(ms: remaining))" : "Run Queue") {
                            let focus = browser.currentFolderId
                            Task { await vm.runDurableQueue(focus: focus) }
                        }
                        .disabled(vm.isReadOnly || vm.isBusy || vm.isRunningDurableQueue || vm.isUpdatingDurablePolicy ||
                                  !hasRunnableJob || remaining > 0)
                        .accessibilityIdentifier("durable-run")
                    }
                    Button("Schedule...") { editingSchedule = true }
                        .disabled(vm.isBusy || vm.isUpdatingDurablePolicy)
                        .accessibilityIdentifier("durable-schedule")
                    Menu {
                        Button(preferences.durableQueuePaused ? "Unpause Queue" : "Pause Queue") {
                            Task { await vm.updateDurablePolicy(paused: !preferences.durableQueuePaused,
                                                                wifiLANOnly: preferences.durableQueueWiFiLANOnly) }
                        }
                        Toggle("Wi-Fi or Ethernet Only", isOn: Binding(
                            get: { preferences.durableQueueWiFiLANOnly },
                            set: { value in
                                Task { await vm.updateDurablePolicy(paused: preferences.durableQueuePaused, wifiLANOnly: value) }
                            }))
                    } label: {
                        Label("Queue Policy", systemImage: "slider.horizontal.3")
                    }
                    .fixedSize()
                    .disabled(vm.isBusy || vm.isUpdatingDurablePolicy)
                    Spacer()
                    Button { Task { await vm.refreshDurableQueue() } } label: {
                        Label("Refresh Queue", systemImage: "arrow.clockwise")
                            .labelStyle(.iconOnly)
                    }
                }
                HStack {
                    Toggle("Run Automatically", isOn: Binding(
                        get: { vm.automaticallyRunDurableQueue },
                        set: { enabled in Task { await vm.setAutomaticDurableQueue(enabled) } }))
                        .disabled(vm.isReadOnly || vm.isBusy)
                        .accessibilityIdentifier("durable-auto")
                    Spacer()
                    Text(ScheduleDraft.summary(vm.durableWindows))
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("durable-schedule-summary")
                }
                Text("New picks upload to \(browser.currentFolderName) (existing jobs keep their destination; navigation prioritizes this folder). Automatic runs stop on lock or quit; turning them off stops future checks, while an already-started run drains queued jobs (including new picks). Lock the vault to stop further dispatch; already-sent writes cannot be recalled.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                if hasRunnableJob, let policyBlock {
                    Label(vm.automaticallyRunDurableQueue ? policyBlock : "Last check: \(policyBlock)", systemImage: "pause.circle")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                if vm.isRunningDurableQueue {
                    if let progress = vm.durableProgress, progress.bytesTotal > 0 {
                        ProgressView("Current group", value: Double(min(progress.bytesDone, progress.bytesTotal)),
                                     total: Double(progress.bytesTotal))
                    } else {
                        ProgressView("Running queue...").controlSize(.small)
                    }
                }
            }
            .padding(12)
            MessagesView()
            Divider()
            if vm.durableJobs.isEmpty {
                PaneMessage(symbol: "tray", title: "No queued uploads", detail: "Queue local files to upload later.")
            } else {
                List(vm.durableJobs) { job in
                    HStack {
                        VStack(alignment: .leading, spacing: 3) {
                            Text(job.name).lineLimit(1)
                            Text(job.error.map { "\(job.state.rawValue.capitalized) - \($0)" } ?? job.state.rawValue.capitalized)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .lineLimit(2)
                        }
                        Spacer()
                        if settling.contains(job.id) {
                            ProgressView().controlSize(.small)
                        } else {
                            actions(job)
                        }
                    }
                }
                .listStyle(.inset)
            }
        }
        .task { await vm.refreshDurableQueue() }
        .sheet(isPresented: $editingSchedule) {
            DurableScheduleEditor(windows: vm.durableWindows)
                .environmentObject(vm)
                .environmentObject(preferences)
        }
    }

    private var policyBlock: String? {
        DurablePolicyBlock.message(helperBlock: vm.durablePolicyBlock, paused: preferences.durableQueuePaused,
                                  wifiLANOnly: preferences.durableQueueWiFiLANOnly, network: vm.durableNetwork)
    }

    private var hasRunnableJob: Bool {
        vm.durableJobs.contains { $0.state == .queued || $0.state == .running }
    }

    private func selectFiles() {
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = true
        panel.canChooseDirectories = false
        let parent = browser.currentFolderId
        let session = vm.durableSession
        guard panel.runModal() == .OK else { return }
        let urls = panel.urls
        Task { await vm.queueDurableFiles(urls, parentID: parent, session: session) }
    }

    private func chooseSource(for job: DurableTransferJob) {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = false
        panel.message = "Choose a file to start a new upload for '\(job.name)'."
        let session = vm.durableSession
        guard panel.runModal() == .OK, let url = panel.url else { return }
        settle(job, session: session) { await vm.replaceDurableSource(url, for: job, session: session) }
    }

    private func settle(_ job: DurableTransferJob, allowsReadOnly: Bool = false, session: UUID? = nil,
                        _ action: @escaping @MainActor () async throws -> Void) {
        let session = session ?? vm.durableSession
        settling.insert(job.id)
        Task {
            defer { settling.remove(job.id) }
            await vm.performDurableRowAction(allowsReadOnly: allowsReadOnly, session: session, action)
        }
    }

    private func actions(_ job: DurableTransferJob) -> some View {
        Menu {
            switch job.state {
            case .queued, .running:
                Button("Cancel Upload") { settle(job, allowsReadOnly: true) { _ = try await vm.transport.transferCancel(jobID: job.id) } }
            case .failed, .cancelled:
                Button("Retry") { settle(job) { _ = try await vm.transport.transferResume(jobID: job.id) } }
                    .disabled(vm.isReadOnly)
                Button("Choose Source Again...") { chooseSource(for: job) }
                    .disabled(vm.isReadOnly)
            case .done:
                EmptyView()
            }
            if job.state != .running {
                Button("Remove from Queue", role: .destructive) {
                    settle(job, allowsReadOnly: true) { _ = try await vm.transport.transferRemove(jobID: job.id) }
                }
            }
        } label: {
            Label("Actions for \(job.name)", systemImage: "ellipsis.circle")
                .labelStyle(.iconOnly)
        }
        .menuStyle(.borderlessButton)
        .fixedSize()
    }
}

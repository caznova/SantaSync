import SsyncMacCore
import SwiftUI

struct DurableScheduleEditor: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var preferences: AppPreferences
    @Environment(\.dismiss) private var dismiss
    @State private var draft: ScheduleDraft
    @State private var saveFailed = false

    init(windows: [TransferWindow]) {
        _draft = State(initialValue: ScheduleDraft(windows: windows))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Transfer Schedule (UTC)").font(.headline)
            Text("Allow the queue during any listed window, every day. Use HH:mm in UTC (no daylight-saving adjustment). An earlier end crosses midnight; 24:00 is allowed only as an end. With no windows, the queue is allowed all day.")
            Text("This schedule updates the shared admission policy in memory until you quit sSync (it can also defer uncached blob reads such as pins or thumbnails). Pause and network restrictions still apply. The legacy Upload Files flow does not use this schedule.")
                .foregroundStyle(.secondary)
            if !draft.rows.isEmpty {
                ScrollView {
                    VStack(alignment: .leading, spacing: 8) {
                        ForEach($draft.rows) { $row in
                            let id = row.id
                            let index = draft.rows.firstIndex { $0.id == id } ?? 0
                            HStack {
                                TextField("Start (UTC)", text: $row.start)
                                    .accessibilityIdentifier("schedule-start-\(index)")
                                TextField("End (UTC)", text: $row.end)
                                    .accessibilityIdentifier("schedule-end-\(index)")
                                Button("Remove") { draft.removeRow(id: id) }
                                    .accessibilityIdentifier("schedule-remove-\(index)")
                            }
                        }
                    }
                    .padding(4)
                }
                .frame(height: CGFloat(min(draft.rows.count, 6) * 36))
            }
            Button("Add Window") { draft.addRow() }
                .disabled(!draft.canAddRow)
                .accessibilityIdentifier("schedule-add")
            if draft.windows == nil {
                Text("Enter valid UTC times with different start and end values.").foregroundStyle(.red)
            } else if saveFailed {
                Text("Could not confirm the new schedule with the helper.")
                    .foregroundStyle(.red)
            }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Apply Schedule") {
                    guard let windows = draft.windows else { return }
                    Task {
                        if await vm.updateDurablePolicy(paused: preferences.durableQueuePaused,
                                                        wifiLANOnly: preferences.durableQueueWiFiLANOnly,
                                                        windows: windows) {
                            dismiss()
                        } else {
                            saveFailed = true
                        }
                    }
                }
                .keyboardShortcut(.defaultAction)
                .disabled(!draft.canApply)
                .accessibilityIdentifier("schedule-apply")
            }
        }
        .disabled(vm.isUpdatingDurablePolicy || vm.isBusy)
        .onChange(of: vm.vaultState) { _, state in if state != .unlocked { dismiss() } }
        .padding(20)
        .frame(width: 520)
    }
}

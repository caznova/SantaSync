import Testing
import SsyncMacCore
@testable import SsyncMacApp

/// The daemon's `reclaimed_bytes` is the sum of declared entry lengths (Core's receipt has no
/// physical byte count). User-facing copy must never present it as physical space freed.
@Suite struct SweepCopyTests {
    private let receipt = ManagedSweepReceipt(
        manifest: "m1", request: "r1", reclaimedAt: 1_700_000_100, reclaimedBytes: 250,
        entries: [
            ManagedSweepReceiptEntry(id: "b1", target: "t1", length: 100, generation: 1),
            ManagedSweepReceiptEntry(id: "b2", target: "t2", length: 150, generation: 1),
        ])

    @Test func receiptSummaryLabelsBytesAsDeclared() {
        let summary = SweepCopy.receiptSummary(receipt)
        #expect(summary.contains("2 entries"))
        #expect(summary.contains(UserMessages.bytes(250)))
        #expect(summary.contains("declared (logical)"))
        #expect(!summary.localizedCaseInsensitiveContains("physical"))
    }

    @Test func noCopyClaimsTheReceiptReportsPhysicalSpace() {
        let preview = ManagedSweepPreview(
            supported: true, manifest: "m1", totalBytes: 250, entries: [])
        let copy = [SweepCopy.caveat, SweepCopy.confirmMessage(preview), SweepCopy.receiptPhysical]
        for text in copy {
            #expect(!text.contains("reports what was actually reclaimed"), "\(text)")
            #expect(!text.contains("receipt shows the reclaimed bytes"), "\(text)")
        }
        #expect(SweepCopy.receiptPhysical.contains("not reported"))
        #expect(SweepCopy.caveat.contains("not reported"))
        #expect(SweepCopy.confirmMessage(preview).contains("not reported"))
    }
}

/// Forgetting a pending declaration is local only; the copy must not promise a server abort or deletion.
@Suite struct GcPendingCopyTests {
    @Test func forgetCopyIsLocalOnly() {
        #expect(GcPendingCopy.forgetMessage.contains("Nothing is sent to the server"))
        #expect(GcPendingCopy.forgetMessage.contains("busy"))
        #expect(GcPendingCopy.explanation.contains("never creates a new one"))
        for text in [GcPendingCopy.forgetMessage, GcPendingCopy.forgetHelp] {
            #expect(!text.localizedCaseInsensitiveContains("abort"), "\(text)")
            #expect(!text.localizedCaseInsensitiveContains("cancel"), "\(text)")
        }
    }
}

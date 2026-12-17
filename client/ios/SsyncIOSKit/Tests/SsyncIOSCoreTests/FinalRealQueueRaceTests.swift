#if os(macOS)
import Foundation
import Testing
@testable import SsyncIOSCore

// Share the receipt race suite's serialization: both tests deliberately saturate
// process-global BlockingIO lanes, so running them concurrently tests the harness instead.
extension ReceiptRaceTests {
    @Test(arguments: [false, true]) func lockDuringReceiptBindPreservesQueuedJobs(explicitCancel: Bool) async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
            settings.prefs.transferPolicyPaused = true
            let client = try await RealVaultClient.open(paths: paths)
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            let tm = TransferManager(vault: vm, storagePaths: paths)
            let file = tmp.url.appendingPathComponent("source"); try Data([1]).write(to: file)
            let entered = TestSignal(), release = DispatchSemaphore(value: 0)
            DispatchQueue.global().async {
                client.journalDirLock.withLock { entered.signal(); _ = release.wait(timeout: .now() + 30) }
            }
            await entered.wait(); defer { release.signal() }
            try await tm.beginUpload(parentID: VaultNode.rootID, specs: [
                .init(sourceURL: file, name: "first", size: 1), .init(sourceURL: file, name: "second", size: 1)])
            // Both native commits have happened, but receipt binding cannot finish.
            try await eventually { (try? await client.transferList(offset: 0, limit: 100).count) == 2 }
            let barrier = tm.durableEnqueueBarrier()
            let row = try #require(tm.rows.first { $0.name == "second" })
            #expect(row.status == .queued)
            if explicitCancel {
                tm.cancelItem(row.id)
                #expect(tm.rows.first { $0.id == row.id }?.status == .cancelling)
                tm.clearFinished(); #expect(tm.rows.contains { $0.id == row.id })
            }
            vm.lock(); release.signal(); await vm.waitForClose()
            try #require(await vm.unlockWithPassword("p"))
            await barrier.value; await tm.drainWorker(); await tm.drainDurableQueue()
            let jobs = try await client.transferList(offset: 0, limit: 100)
            #expect(jobs.count == 2)
            #expect(jobs.allSatisfy { $0.state == .queued })
            #expect(await tm.restoreDurableUploads() == 2)
            #expect(tm.rows.allSatisfy { $0.status == .paused })
            #expect(try await client.lookupExactChildren(parentId: VaultNode.rootID, name: "second").isEmpty)
            await vm.resetVault(); #expect(!vm.eraseIncomplete)
        }
    }
}
#endif

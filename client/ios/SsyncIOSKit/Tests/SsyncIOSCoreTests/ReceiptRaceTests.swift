#if os(macOS)
import Foundation
import Testing
@testable import SsyncIOSCore

@Suite(.serialized) struct ReceiptRaceTests {
    @Test @MainActor func realCancelledEnqueueMustNotRestore() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
            settings.prefs.transferPolicyPaused = true
            let client = try await RealVaultClient.open(paths: paths), vm = VaultViewModel(client: client, preferences: settings.prefs)
            #expect(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            let lease = try vm.gate.acquire(), tm = TransferManager(vault: vm, storagePaths: paths)
            let source = tmp.url.appendingPathComponent("source"); try Data([1]).write(to: source)
            let acquired = TestSignal(), release = DispatchSemaphore(value: 0)
            DispatchQueue.global().async { client.journalDirLock.withLock { acquired.signal(); _ = release.wait(timeout: .now() + 15) } }
            await acquired.wait()
            defer { release.signal() }
            try await tm.beginUpload(parentID: VaultNode.rootID, specs: (0..<5).map { .init(sourceURL: source, name: "cancel-\($0)", size: 1) })
            try await eventually { lease.nativeWorkers >= 4 }
            try await eventually { (try? await client.transferList(offset: 0, limit: 100).count) == 5 }
            // Four binds occupy the transfer lane; the fifth bind is queued, after SQL commit.
            try await Task.sleep(for: .milliseconds(100))
            tm.cancelAll(); release.signal(); await tm.drainWorker()
            try await Task.sleep(for: .milliseconds(300))
            let jobs = try await client.transferList(offset: 0, limit: 100)
            print("PROBE real cancel states=\(jobs.map { "\($0.name):\($0.state)" })")
            #expect(!jobs.contains { $0.state == .queued })
            vm.lock(); await vm.waitForClose(); #expect(await vm.unlockWithPassword("p"))
            let added = await tm.restoreDurableUploads()
            print("PROBE real cancelled restore count=\(added) names=\(tm.rows.map(\.name))")
            #expect(added == 0)
            await vm.resetVault()
        }
    }
    @Test(arguments: [false, true]) @MainActor func orphanSweepMustPreserveNewlyEnqueuedReceipt(retire: Bool) async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
            let client = try await RealVaultClient.open(paths: paths), vm = VaultViewModel(client: client, preferences: settings.prefs)
            #expect(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            let tm = TransferManager(vault: vm, storagePaths: paths)
            // Delay only cleanup work; the query/control/receipt-write lanes remain available.
            let release = DispatchSemaphore(value: 0)
            let entered = (0..<4).map { _ in TestSignal() }
            let blockers = entered.map { signal in Task {
                try await BlockingIO.cleanup.run { signal.signal(); _ = release.wait(timeout: .now() + 15) }
            } }
            for signal in entered { await signal.wait() }
            defer { for _ in 0..<4 { release.signal() } }
            let restore = Task { await tm.restoreDurableUploads() }
            // Empty Core snapshot completes; cleanup cannot start until all blockers release.
            try await Task.sleep(for: .milliseconds(300))
            if retire {
                vm.lock(); await vm.waitForClose()
                #expect(await vm.unlockWithPassword("p"))
            }
            let source = tmp.url.appendingPathComponent("source"); try Data([1]).write(to: source)
            let pin = try PinnedUploadSource.open(url: source, displayName: "new", mime: "")
            let lease = try vm.gate.acquire()
            let job = try await lease.call { try await client.transferEnqueue(request: UploadRequest(parentID: VaultNode.rootID, name: "new", size: 1)) }
            let key = try await client.exportSessionKey(); defer { key.wipe() }
            try client.bindDurableReceipt(job: job, pin: pin, key: key, restored: false, lease: lease)
            let receipt = paths.dataDir.appendingPathComponent(DurableSourceIdentity.leaf(job))
            #expect(FileManager.default.fileExists(atPath: receipt.path))
            for _ in 0..<4 { release.signal() }; for blocker in blockers { _ = try await blocker.value }
            _ = await restore.value
            let jobs = try await client.transferList(offset: 0, limit: 10)
            print("PROBE sweep retired=\(retire) live jobs=\(jobs.map(\.id)) receiptExists=\(FileManager.default.fileExists(atPath: receipt.path))")
            #expect(jobs.map(\.id).contains(job))
            #expect(FileManager.default.fileExists(atPath: receipt.path))
            await vm.resetVault()
        }
    }
    @Test @MainActor func interruptedReceiptTempMustBeErased() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
            let client = try await RealVaultClient.open(paths: paths), vm = VaultViewModel(client: client, preferences: settings.prefs)
            #expect(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            // Exact pre-rename layout produced by bind if a process dies after synchronize().
            let leftover = paths.dataDir.appendingPathComponent(".upload-source-1.mac.tmp-00000000-0000-0000-0000-000000000001")
            let final = paths.dataDir.appendingPathComponent("upload-source-2.mac")
            try Data(repeating: 0x42, count: 32).write(to: leftover)
            try Data(repeating: 0x43, count: 32).write(to: final)
            await vm.resetVault()
            #expect(!FileManager.default.fileExists(atPath: final.path))
            try await client.verifyErase()
            let existsAfterErase = FileManager.default.fileExists(atPath: leftover.path)
            print("PROBE eraseIncomplete=\(vm.eraseIncomplete) tempExists=\(existsAfterErase) verifyErase=success")
            #expect(existsAfterErase == false)
            // A verifier must independently catch residue, even after reset reports success.
            try Data(repeating: 0x44, count: 32).write(to: leftover)
            await #expect(throws: SsyncClientError.io) { try await client.verifyErase() }
            try await client.reset(); try await client.verifyErase()
        }
    }
}
#endif

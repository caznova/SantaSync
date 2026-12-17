import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

// Scoped durable queue (`runDurableQueue`) reconciliation races, review f15fc099 R1-R3.
// Applies on f15fc099 + Swift delta 3dd0bfe3 (test-only, fake-backed, no network).
// Each test pins the corrected behaviour: expected RED on 3dd0bfe3, GREEN once fixed.
// Orderings are fixed by TestGate barriers inside the fake and manager seams.

/// A fake whose scoped driver, enqueue, removal and listing can be held or interleaved.
private final class ReconcileFake: FakeVaultClient, @unchecked Sendable {
    /// Entered after Core committed the scoped run, before the result reaches Swift.
    let heldAfterRun = TestValue<TestGate?>(nil)
    /// Entered after Core inserted the job, before `transferEnqueue` returns to Swift.
    let heldEnqueue = TestValue<TestGate?>(nil)
    /// Entered before Core removes the job.
    let heldRemove = TestValue<TestGate?>(nil)
    /// Entered inside `transferList` before returning the page.
    let heldList = TestValue<TestGate?>(nil)
    /// Removed from Core immediately before the next `transferList` at offset 1000.
    let removeBeforePage2 = TestValue<UInt64?>(nil)
    /// Number of upcoming `transferList` pages to omit a job from (simulates repeated snapshot instability).
    let hideFromListCount = TestValue<[UInt64: Int]>([:])
    /// Throw on `transferList` when `true` (simulates snapshot failure).
    let failList = TestValue(false)
    /// Throw on `transferList(offset: 1000, ...)` when `true` (simulates partial snapshot failure on page 2).
    let failPage2 = TestValue(false)
    /// Open the first eligible source then throw `.network` without settling the Core job.
    let failAfterOpen = TestValue(false)
    let opened = TestValue<[UInt64]>([]), runs = TestValue(0)

    private static func take(_ slot: TestValue<TestGate?>) -> TestGate? {
        var gate: TestGate?; slot.update { gate = $0; $0 = nil }; return gate
    }

    override func transferRunQueueEligible(eligible: [UInt64], maxJobs: UInt32, sources: any VaultTransferSources, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UInt32 {
        runs.update { $0 += 1 }
        if failAfterOpen.value, let first = eligible.first {
            failAfterOpen.update { $0 = false }
            _ = try sources.open(job: first)
            opened.update { $0.append(first) }
            throw SsyncClientError.network
        }
        let result = try await super.transferRunQueueEligible(eligible: eligible, maxJobs: maxJobs, sources: OpenRecorder(base: sources, opened: opened), progress: progress, cancel: cancel)
        if let gate = Self.take(heldAfterRun) { await gate.enter() }
        return result
    }

    override func transferEnqueue(request: UploadRequest) async throws -> UInt64 {
        let job = try await super.transferEnqueue(request: request)
        if let gate = Self.take(heldEnqueue) { await gate.enter() }
        return job
    }

    override func transferRemove(job: UInt64) async throws {
        if let gate = Self.take(heldRemove) { await gate.enter() }
        try await super.transferRemove(job: job)
    }

    override func transferList(offset: UInt32, limit: UInt32) async throws -> [VaultTransferJob] {
        if let gate = Self.take(heldList) { await gate.enter() }
        if failList.value { throw SsyncClientError.network }
        if offset == 1000 && failPage2.value { throw SsyncClientError.network }
        if offset == 1000 {
            var victim: UInt64?; removeBeforePage2.update { victim = $0; $0 = nil }
            if let victim { try await super.transferRemove(job: victim) }
        }
        let page = try await super.transferList(offset: offset, limit: limit)
        return page.filter { job in
            var hide = false
            hideFromListCount.update { counts in
                if let remaining = counts[job.id], remaining > 0 {
                    counts[job.id] = remaining - 1
                    hide = true
                }
            }
            return !hide
        }
    }
}

private struct OpenRecorder: VaultTransferSources {
    let base: any VaultTransferSources
    let opened: TestValue<[UInt64]>
    func open(job: UInt64) throws -> any VaultByteSource {
        opened.update { $0.append(job) }
        return try base.open(job: job)
    }
}

@Suite("Durable queue reconcile: pause vs completion, in-flight adoption, paged snapshot") @MainActor
struct DurableQueueReconcileRaceTests {
    @MainActor final class Env {
        fileprivate let fake = ReconcileFake()
        let settings = TestSettings(), vm: VaultViewModel, manager: TransferManager, tmp: TempDirectory

        init() async throws {
            vm = VaultViewModel(client: fake, preferences: settings.prefs)
            try #require(await vm.createVault(url: "https://example.test", token: "t", deviceName: "d", password: "p"))
            await vm.reportNetworkClass(.wifi)
            tmp = try TempDirectory()
            manager = TransferManager(vault: vm, protectedPaths: [tmp.url], storagePaths: try tmp.paths(), durableUploads: true)
        }

        func upload(_ name: String) async throws {
            let file = tmp.url.appendingPathComponent(name), bytes = Data(name.utf8)
            try bytes.write(to: file)
            let pin = try PinnedUploadSource.open(url: file, displayName: name, mime: "text/plain", cache: ParentAnchorCache())
            try #require(pin.size == UInt64(bytes.count))
            try await manager.beginUpload(parentID: VaultNode.rootID, sources: [pin])
        }

        func row(_ name: String) throws -> TransferRow { try #require(manager.rows.first { $0.name == name }) }
        func jobs() async throws -> [VaultTransferJob] { try await fake.transferList(offset: 0, limit: 1000) }
        func finish() async { vm.lock(); await vm.waitForClose() }
    }

    // R1: a pause landing after Core committed `done` must not hide the completion.
    @Test func pauseAfterCommittedCompletionStaysFinished() async throws {
        let env = try await Env(), afterRun = TestGate()
        env.fake.heldAfterRun.update { $0 = afterRun }
        try await env.upload("done.txt")
        await afterRun.waitForEntry()
        do {
            let id = try env.row("done.txt").id, job = try #require(env.manager.durableJobID(for: id))
            // Precondition: Core settled the job; the row is still owned by the live driver.
            let core = try #require(try await env.jobs().first { $0.id == job })
            try #require(core.state == .done && !core.nodeID.isEmpty)
            env.manager.pause(id)
            try #require(try env.row("done.txt").status == .pausing)
            await afterRun.release()
            await env.manager.drainWorker()

            let row = try env.row("done.txt")
            #expect(row.status == .finished)
            #expect(row.nodeID == core.nodeID)
            #expect(row.errorMessage == nil)
            env.manager.pause(id)
            await env.manager.resume(id)
            await env.manager.drainWorker()
            #expect(try env.row("done.txt").status == .finished)
            #expect(env.fake.opened.value == [job])
            #expect(try await env.jobs().filter { $0.name == "done.txt" }.map(\.state) == [.done])
            #expect(env.fake.content(for: try #require(core.nodeID)) == Data("done.txt".utf8))
            await env.finish()
        } catch {
            await afterRun.release(); await env.finish(); throw error
        }
    }

    // R2: the no-eligible fallback must not fail a row whose enqueue is still in flight.
    @Test func inFlightEnqueueIsNotFailedByEmptyReconcile() async throws {
        let env = try await Env(), remove = TestGate(), enqueue = TestGate()
        let parkedOnTail = TestSignal(), emptyReconcile = TestSignal()
        env.manager.onDurableQueueWaitForTail = { parkedOnTail.signal() }
        env.manager.onDurableQueueEmpty = { emptyReconcile.signal() }
        try await env.upload("x.txt")
        await env.manager.drainWorker()
        try #require(try env.row("x.txt").status == .finished)
        env.fake.runs.update { $0 = 0 }
        env.fake.heldRemove.update { $0 = remove }
        env.manager.clearFinished()
        await remove.waitForEntry() // Queue-admin tail is now held.
        do {
            try await env.upload("b.txt")
            await env.manager.durableEnqueueBarrier().value
            await parkedOnTail.wait() // Worker parks on the held tail inside runDurableQueue.
            let b = try env.row("b.txt").id
            try #require(env.manager.durableJobID(for: b) != nil && env.fake.runs.value == 0)
            env.manager.pause(b)
            try #require(try env.row("b.txt").status == .paused)

            env.fake.heldEnqueue.update { $0 = enqueue }
            try await env.upload("c.txt")
            await enqueue.waitForEntry() // Core holds C's job; Swift has not adopted it.
            let c = try env.row("c.txt").id
            try #require(env.manager.durableJobID(for: c) == nil && env.manager.rows.first { $0.id == c }?.status == .queued)

            await remove.release()
            await emptyReconcile.wait() // Worker computes candidates with only C queued.
            #expect(try env.row("c.txt").status == .queued)

            await enqueue.release()
            await env.manager.durableEnqueueBarrier().value
            await env.manager.drainWorker()
            let job = try #require(env.manager.durableJobID(for: c))
            #expect(try env.row("c.txt").status == .finished)
            #expect(try await env.jobs().filter { $0.name == "c.txt" }.map(\.id) == [job])
            #expect(try await env.jobs().first { $0.id == job }?.state == .done)
            #expect(env.fake.opened.value.filter { $0 == job }.count == 1)
            #expect(try env.row("b.txt").status == .paused)
            await env.finish()
        } catch {
            await remove.release(); await enqueue.release(); await env.finish(); throw error
        }
    }

    // R3: a removal between snapshot pages must not drop a member Core completed.
    @Test func removalBetweenSnapshotPagesKeepsCompletedMember() async throws {
        let env = try await Env(), afterRun = TestGate()
        env.fake.heldAfterRun.update { $0 = afterRun }
        try await env.upload("member.txt")
        await afterRun.waitForEntry()
        do {
            let id = try env.row("member.txt").id, job = try #require(env.manager.durableJobID(for: id))
            var fillers: [UInt64] = []
            for n in 0..<1000 {
                fillers.append(try await env.fake.transferEnqueue(request: UploadRequest(parentID: VaultNode.rootID, name: "filler-\(n)", size: 1)))
            }
            // Precondition: 1,001 rows, member is the oldest, so it is alone on page 2 (ORDER BY id DESC).
            try #require(fillers.allSatisfy { $0 > job } && Set(fillers).count == 1000)
            let page2 = try await env.fake.transferList(offset: 1000, limit: 1000)
            try #require(page2.map(\.id) == [job] && page2.first?.state == .done)
            env.fake.removeBeforePage2.update { $0 = fillers[0] }
            await afterRun.release()
            await env.manager.drainWorker()

            try #require(env.fake.removeBeforePage2.value == nil) // The interleaving happened.
            let row = try env.row("member.txt")
            #expect(row.status == .finished)
            #expect(row.nodeID != nil)
            #expect(env.manager.durableJobID(for: id) == job)
            #expect(env.fake.opened.value == [job])
            let all = try await env.fake.transferList(offset: 0, limit: 1000) + env.fake.transferList(offset: 1000, limit: 1000)
            #expect(all.filter { $0.name == "member.txt" }.map(\.state) == [.done])
            await env.finish()
        } catch {
            await afterRun.release(); await env.finish(); throw error
        }
    }

    // M1: a late cancel landing after Core committed `done` must preserve completion and nodeID.
    @Test func cancelAfterCommittedCompletionStaysFinished() async throws {
        let env = try await Env(), afterRun = TestGate()
        env.fake.heldAfterRun.update { $0 = afterRun }
        try await env.upload("done-cancel.txt")
        await afterRun.waitForEntry()
        do {
            let id = try env.row("done-cancel.txt").id, job = try #require(env.manager.durableJobID(for: id))
            let core = try #require(try await env.jobs().first { $0.id == job })
            try #require(core.state == .done && !core.nodeID.isEmpty)
            env.manager.cancelItem(id)
            try #require(try env.row("done-cancel.txt").status == .cancelling)
            await afterRun.release()
            await env.manager.drainWorker()
            await env.manager.drainDurableQueue()

            let row = try env.row("done-cancel.txt")
            #expect(row.status == .finished)
            #expect(row.nodeID == core.nodeID)
            #expect(row.errorMessage == nil)
            #expect(env.fake.opened.value == [job])
            #expect(try await env.jobs().filter { $0.name == "done-cancel.txt" }.map(\.state) == [.done])
            #expect(env.fake.content(for: try #require(core.nodeID)) == Data("done-cancel.txt".utf8))
            await env.finish()
        } catch {
            await afterRun.release(); await env.finish(); throw error
        }
    }

    // M2: repeated unstable snapshots that miss a member must mark unconfirmed, not definitively fail.
    @Test func repeatedSnapshotInstabilityMarksUnconfirmedInsteadOfFailing() async throws {
        let env = try await Env(), afterRun = TestGate()
        env.fake.heldAfterRun.update { $0 = afterRun }
        try await env.upload("unstable.txt")
        await afterRun.waitForEntry()
        do {
            let id = try env.row("unstable.txt").id, job = try #require(env.manager.durableJobID(for: id))
            env.fake.hideFromListCount.update { $0[job] = 2 }
            await afterRun.release()
            await env.manager.drainWorker()

            try #require(env.fake.hideFromListCount.value[job] == 0)
            let row = try env.row("unstable.txt")
            #expect(row.status == .unconfirmed)
            #expect(env.manager.durableJobID(for: id) == job)
            #expect(try await env.jobs().filter { $0.name == "unstable.txt" }.map(\.state) == [.done])
            await env.finish()
        } catch {
            await afterRun.release(); await env.finish(); throw error
        }
    }

    // M1: snapshot failure with pending pause must not falsely report resumable `.paused`.
    @Test func snapshotFailureWithPendingPauseMarksUnconfirmedNotPaused() async throws {
        let env = try await Env(), afterRun = TestGate()
        env.fake.heldAfterRun.update { $0 = afterRun }
        try await env.upload("snap-pause.txt")
        await afterRun.waitForEntry()
        do {
            let id = try env.row("snap-pause.txt").id, job = try #require(env.manager.durableJobID(for: id))
            env.manager.pause(id)
            try #require(try env.row("snap-pause.txt").status == .pausing)
            env.fake.failList.update { $0 = true }
            await afterRun.release()
            await env.manager.drainWorker()

            let row = try env.row("snap-pause.txt")
            #expect(row.status == .unconfirmed)
            #expect(env.manager.durableJobID(for: id) == job)
            #expect(env.fake.runs.value == 1)
            env.fake.failList.update { $0 = false }
            #expect(try await env.jobs().filter { $0.name == "snap-pause.txt" }.map(\.state) == [.done])
            await env.finish()
        } catch {
            env.fake.failList.update { $0 = false }; await afterRun.release(); await env.finish(); throw error
        }
    }

    // M1: snapshot failure with pending cancel must not falsely report terminal `.cancelled`.
    @Test func snapshotFailureWithPendingCancelMarksUnconfirmedNotCancelled() async throws {
        let env = try await Env(), afterRun = TestGate()
        env.fake.heldAfterRun.update { $0 = afterRun }
        try await env.upload("snap-cancel.txt")
        await afterRun.waitForEntry()
        do {
            let id = try env.row("snap-cancel.txt").id, job = try #require(env.manager.durableJobID(for: id))
            env.manager.cancelItem(id)
            try #require(try env.row("snap-cancel.txt").status == .cancelling)
            env.fake.failList.update { $0 = true }
            await afterRun.release()
            await env.manager.drainWorker()
            await env.manager.drainDurableQueue()

            let row = try env.row("snap-cancel.txt")
            #expect(row.status == .unconfirmed)
            #expect(env.manager.durableJobID(for: id) == job)
            #expect(env.fake.runs.value == 1)
            env.fake.failList.update { $0 = false }
            #expect(try await env.jobs().filter { $0.name == "snap-cancel.txt" }.map(\.state) == [.done])
            await env.finish()
        } catch {
            env.fake.failList.update { $0 = false }; await afterRun.release(); await env.finish(); throw error
        }
    }

    // M1: repeated snapshot omission with pending pause or cancel must not falsely report `.paused` or `.cancelled`.
    @Test func repeatedSnapshotOmissionWithPauseOrCancelDoesNotFalselySettle() async throws {
        let env = try await Env(), afterRun = TestGate()
        env.fake.heldAfterRun.update { $0 = afterRun }
        try await env.upload("omit-pause.txt")
        await afterRun.waitForEntry()
        do {
            let pauseID = try env.row("omit-pause.txt").id, pauseJob = try #require(env.manager.durableJobID(for: pauseID))
            env.manager.pause(pauseID)
            env.fake.hideFromListCount.update { $0[pauseJob] = 2 }
            await afterRun.release()
            await env.manager.drainWorker()
            #expect(try env.row("omit-pause.txt").status == .unconfirmed)
            #expect(env.fake.runs.value == 1)
        } catch {
            await afterRun.release(); await env.finish(); throw error
        }

        let afterRun2 = TestGate()
        env.fake.heldAfterRun.update { $0 = afterRun2 }
        try await env.upload("omit-cancel.txt")
        await afterRun2.waitForEntry()
        do {
            let cancelID = try env.row("omit-cancel.txt").id, cancelJob = try #require(env.manager.durableJobID(for: cancelID))
            env.manager.cancelItem(cancelID)
            env.fake.hideFromListCount.update { $0[cancelJob] = 3 }
            await afterRun2.release()
            await env.manager.drainWorker()
            await env.manager.drainDurableQueue()
            #expect(try env.row("omit-cancel.txt").status == .unconfirmed)
            #expect(env.manager.durableJobID(for: cancelID) == cancelJob)
            #expect(try await env.jobs().filter { $0.name == "omit-cancel.txt" }.map(\.state) == [.done])
            await env.finish()
        } catch {
            await afterRun2.release(); await env.finish(); throw error
        }
    }

    // M1: partial snapshot failure preserves first-scan `.done` evidence while missing members become `.unconfirmed`.
    @Test func partialSnapshotFailurePreservesFirstScanDone() async throws {
        let env = try await Env(), gateX = TestGate(), afterRun = TestGate()
        env.fake.heldAfterRun.update { $0 = gateX }
        try await env.upload("x.txt")
        await gateX.waitForEntry()
        do {
            try await env.upload("page2-member.txt")
            await env.manager.durableEnqueueBarrier().value
            for n in 0..<1000 {
                _ = try await env.fake.transferEnqueue(request: UploadRequest(parentID: VaultNode.rootID, name: "pad-\(n)", size: 1))
            }
            try await env.upload("page1-done.txt")
            await env.manager.durableEnqueueBarrier().value

            env.fake.heldAfterRun.update { $0 = afterRun }
            await gateX.release()
            await afterRun.waitForEntry()

            let jobs = try await env.jobs()
            let doneJob = try #require(jobs.first { ($0.name == "page1-done.txt" || $0.name == "page2-member.txt") && $0.state == .done })
            // Ensure the finished job is on page 1 (offset 0) if page1-done.txt finished, or check whichever finished on page 1:
            let aID = try env.row("page1-done.txt").id, bID = try env.row("page2-member.txt").id
            if doneJob.name == "page1-done.txt" {
                env.manager.cancelItem(aID)
                env.fake.failPage2.update { $0 = true }
                await afterRun.release()
                await env.manager.drainWorker()
                await env.manager.drainDurableQueue()

                let rowA = try env.row("page1-done.txt")
                #expect(rowA.status == .finished)
                #expect(rowA.nodeID == doneJob.nodeID)
                #expect(try env.row("page2-member.txt").status == .unconfirmed)
            } else {
                // page2-member.txt ran first; fail page 2 so it becomes unconfirmed, then finish page1-done.txt on page 1.
                env.manager.cancelItem(bID)
                env.fake.failPage2.update { $0 = true }
                await afterRun.release()
                await env.manager.drainWorker()
                await env.manager.drainDurableQueue()
                #expect(try env.row("page2-member.txt").status == .unconfirmed)
                #expect(try env.row("page1-done.txt").status == .finished)
            }
            env.fake.failPage2.update { $0 = false }
            await env.finish()
        } catch {
            env.fake.failPage2.update { $0 = false }; await gateX.release(); await afterRun.release(); await env.finish(); throw error
        }
    }

    // M2: concurrent restore during an in-flight enqueue cancellation must retain a single exclusive owner.
    @Test func concurrentRestoreDuringInFlightEnqueueCancelRetainsExclusiveOwner() async throws {
        let env = try await Env(), verifyGate = TestGate()
        env.manager.onBeforeVerifyDurableSource = { _ in
            env.manager.onBeforeVerifyDurableSource = nil
            await verifyGate.enter()
        }
        try await env.upload("owner-race.txt")
        await verifyGate.waitForEntry()
        do {
            let id = try env.row("owner-race.txt").id
            let restored = await env.manager.restoreDurableUploads()
            #expect(restored == 0)
            #expect(env.manager.rows.count == 1)
            env.manager.cancelItem(id)
            await verifyGate.release()
            await env.manager.durableEnqueueBarrier().value
            await env.manager.drainWorker()
            await env.manager.drainDurableQueue()

            #expect(env.manager.rows.count == 1)
            let row = try env.row("owner-race.txt")
            #expect(row.status == .cancelled)
            let job = try #require(env.manager.durableJobID(for: row.id))
            #expect(try await env.jobs().filter { $0.id == job }.map(\.state) == [.cancelled])
            #expect(!env.manager.restoredJobIDs.contains(job))
            await env.finish()
        } catch {
            await verifyGate.release(); await env.finish(); throw error
        }
    }

    // S1: starting a fresh upload from a durable unconfirmed row retires its queued Core job cleanly without conflict.
    @Test func startFreshUploadFromUnconfirmedRetiresQueuedDurableJobWithoutConflict() async throws {
        let env = try await Env()
        env.fake.failAfterOpen.update { $0 = true }
        try await env.upload("fresh-unconfirmed.txt")
        await env.manager.drainWorker()
        let id = try env.row("fresh-unconfirmed.txt").id
        let oldJob = try #require(env.manager.durableJobID(for: id))
        #expect(try env.row("fresh-unconfirmed.txt").status == .unconfirmed)
        #expect(try await env.jobs().first { $0.id == oldJob }?.state == .queued)

        await env.manager.startFreshUploadFromUnconfirmed(id: id)
        await env.manager.drainWorker()
        let finished = try #require(env.manager.rows.last { $0.name == "fresh-unconfirmed.txt" })
        #expect(finished.status == .finished)
        #expect(finished.id != id)
        #expect(env.manager.rows.first { $0.id == id }?.status == .unconfirmed)
        env.manager.discardUnconfirmed(id: id)
        await env.manager.drainDurableQueue()
        #expect(env.manager.rows.count == 1)
        #expect(env.fake.allNodes.contains { $0.name == "fresh-unconfirmed.txt" })
        await env.finish()
    }

    // S1: if the retained durable job actually finished in Core, startFreshUploadFromUnconfirmed settles it instead of replaying.
    @Test func startFreshUploadFromUnconfirmedSettlesDoneDurableJobWithoutReplay() async throws {
        let env = try await Env(), afterRun = TestGate()
        env.fake.heldAfterRun.update { $0 = afterRun }
        try await env.upload("already-done.txt")
        await afterRun.waitForEntry()
        do {
            let id = try env.row("already-done.txt").id
            let job = try #require(env.manager.durableJobID(for: id))
            env.fake.hideFromListCount.update { $0[job] = 2 }
            await afterRun.release()
            await env.manager.drainWorker()
            #expect(try env.row("already-done.txt").status == .unconfirmed)

            await env.manager.startFreshUploadFromUnconfirmed(id: id)
            await env.manager.drainWorker()
            #expect(env.manager.rows.count == 1)
            let row = try env.row("already-done.txt")
            #expect(row.status == .finished)
            #expect(row.nodeID != nil)
            #expect(env.fake.runs.value == 1)
            await env.finish()
        } catch {
            await afterRun.release(); await env.finish(); throw error
        }
    }

    // S-a: if the retained durable job is missing from the snapshot, Start fresh surfaces a specific message without unsafe replay.
    @Test func startFreshUploadFromUnconfirmedMissingSnapshotShowsSpecificMessageWithoutReplay() async throws {
        let env = try await Env(), afterRun = TestGate()
        env.fake.heldAfterRun.update { $0 = afterRun }
        try await env.upload("missing-snapshot.txt")
        await afterRun.waitForEntry()
        do {
            let id = try env.row("missing-snapshot.txt").id
            let job = try #require(env.manager.durableJobID(for: id))
            env.fake.hideFromListCount.update { $0[job] = 3 }
            await afterRun.release()
            await env.manager.drainWorker()
            #expect(try env.row("missing-snapshot.txt").status == .unconfirmed)

            await env.manager.startFreshUploadFromUnconfirmed(id: id)
            await env.manager.drainWorker()
            let row = try env.row("missing-snapshot.txt")
            #expect(row.status == .unconfirmed)
            #expect(row.errorMessage == TransferManager.unconfirmedJobMissingMessage)
            #expect(env.manager.lastError == TransferManager.unconfirmedJobMissingMessage)
            #expect(env.manager.durableJobID(for: id) == job)
            #expect(env.fake.runs.value == 1)
            await env.finish()
        } catch {
            await afterRun.release(); await env.finish(); throw error
        }
    }

    // S-c: concurrent restore after transferEnqueue but before durableAdoptions.insert must not cause a spurious failure or duplicate owner.
    @Test func concurrentRestoreDuringEnqueueBeforeAdoptionDoesNotSpuriouslyFail() async throws {
        let env = try await Env(), adoptGate = TestGate()
        env.manager.onBeforeAdoptDurableJob = { _ in
            env.manager.onBeforeAdoptDurableJob = nil
            await adoptGate.enter()
        }
        try await env.upload("restore-enqueue-race.txt")
        await adoptGate.waitForEntry()
        do {
            let restored = await env.manager.restoreDurableUploads()
            #expect(restored == 1)
            #expect(env.manager.rows.count == 2)
            await adoptGate.release()
            await env.manager.durableEnqueueBarrier().value
            await env.manager.drainWorker()
            await env.manager.drainDurableQueue()

            #expect(env.manager.rows.count == 1)
            let row = try env.row("restore-enqueue-race.txt")
            #expect(row.status == .finished)
            #expect(row.errorMessage == nil)
            let job = try #require(env.manager.durableJobID(for: row.id))
            #expect(!env.manager.restoredJobIDs.contains(job))
            #expect(env.fake.allNodes.contains { $0.name == "restore-enqueue-race.txt" })
            await env.finish()
        } catch {
            await adoptGate.release(); await env.finish(); throw error
        }
    }

    // S1-a: discarding an unconfirmed row while startFreshUploadFromUnconfirmed is suspended in durableSnapshot must not crash, mutate, or replay.
    @Test func startFreshUploadFromUnconfirmedDiscardDuringSnapshotDoesNotCrashOrReplay() async throws {
        let env = try await Env(), listGate = TestGate()
        env.fake.failAfterOpen.update { $0 = true }
        try await env.upload("discard-during-snapshot.txt")
        await env.manager.drainWorker()
        let id = try env.row("discard-during-snapshot.txt").id
        #expect(try env.row("discard-during-snapshot.txt").status == .unconfirmed)
        #expect(env.manager.durableJobID(for: id) != nil)
        #expect(env.fake.runs.value == 1)
        let errorBeforeDiscard = env.manager.lastError

        env.fake.heldList.update { $0 = listGate }
        let fresh = Task { await env.manager.startFreshUploadFromUnconfirmed(id: id) }
        await listGate.waitForEntry()
        env.manager.discardUnconfirmed(id: id)
        #expect(env.manager.rows.isEmpty)
        await listGate.release()
        await fresh.value
        await env.manager.drainWorker()
        await env.manager.drainDurableQueue()

        #expect(env.manager.rows.isEmpty)
        #expect(env.manager.lastError == errorBeforeDiscard)
        #expect(env.fake.runs.value == 1)
        #expect(!env.fake.allNodes.contains { $0.name == "discard-during-snapshot.txt" })
        await env.finish()
    }

    // S1-b: clearing an earlier finished row while startFreshUploadFromUnconfirmed is suspended in durableSnapshot must re-resolve the shifted row index safely.
    @Test func startFreshUploadFromUnconfirmedClearFinishedDuringSnapshotReindexesSafely() async throws {
        let env = try await Env(), listGate = TestGate()
        try await env.upload("done-first.txt")
        await env.manager.drainWorker()
        #expect(try env.row("done-first.txt").status == .finished)

        env.fake.failAfterOpen.update { $0 = true }
        try await env.upload("unconfirmed-second.txt")
        await env.manager.drainWorker()
        let secondID = try env.row("unconfirmed-second.txt").id
        #expect(try env.row("unconfirmed-second.txt").status == .unconfirmed)
        #expect(env.manager.rows.count == 2)

        env.fake.heldList.update { $0 = listGate }
        let fresh = Task { await env.manager.startFreshUploadFromUnconfirmed(id: secondID) }
        await listGate.waitForEntry()
        env.manager.clearFinished()
        #expect(env.manager.rows.count == 1)
        await listGate.release()
        await fresh.value
        await env.manager.drainWorker()
        await env.manager.drainDurableQueue()

        #expect(env.manager.rows.count == 2)
        let freshRow = try #require(env.manager.rows.last)
        #expect(freshRow.name == "unconfirmed-second.txt")
        #expect(freshRow.status == .finished)
        #expect(freshRow.errorMessage == nil)
        #expect(env.fake.allNodes.contains { $0.name == "unconfirmed-second.txt" })
        await env.finish()
    }

    // SHOULD 3-a: if transferRemove succeeds and removeDurableReceipt throws, ownership of the
    // removed job must retire immediately while tracking the receipt so a retry of "Start fresh"
    // cleans up the receipt and starts fresh instead of dead-ending on `.missing`.
    @Test func startFreshUploadFromUnconfirmedReceiptDeleteFailureRetiresJobAndRetriesReceiptCleanup() async throws {
        let env = try await Env()
        env.fake.failAfterOpen.update { $0 = true }
        try await env.upload("partial-retire-retry.txt")
        await env.manager.drainWorker()
        let id = try env.row("partial-retire-retry.txt").id
        let oldJob = try #require(env.manager.durableJobID(for: id))
        #expect(try env.row("partial-retire-retry.txt").status == .unconfirmed)
        #expect(env.fake.runs.value == 1)

        let deletedReceipts = TestValue<[UInt64]>([])
        let shouldFailReceipt = TestValue(true)
        env.manager.removeDurableReceiptOverride = { job, _ in
            if shouldFailReceipt.value { throw SsyncClientError.io }
            deletedReceipts.update { $0.append(job) }
        }

        await env.manager.startFreshUploadFromUnconfirmed(id: id)
        await env.manager.drainWorker()
        await env.manager.drainDurableQueue()

        let jobsAfterPartial = try await env.fake.transferList(offset: 0, limit: 10)
        #expect(!jobsAfterPartial.contains { $0.id == oldJob })
        #expect(env.manager.durableJobID(for: id) == nil)
        #expect(try env.row("partial-retire-retry.txt").status == .unconfirmed)
        #expect(env.manager.lastError == SsyncClientError.io.message)
        #expect(deletedReceipts.value.isEmpty)
        #expect(env.fake.runs.value == 1)

        shouldFailReceipt.update { $0 = false }
        await env.manager.startFreshUploadFromUnconfirmed(id: id)
        await env.manager.drainWorker()
        await env.manager.drainDurableQueue()

        #expect(deletedReceipts.value == [oldJob])
        #expect(env.manager.lastError != TransferManager.unconfirmedJobMissingMessage)
        let freshRow = try #require(env.manager.rows.last)
        #expect(freshRow.name == "partial-retire-retry.txt")
        #expect(freshRow.status == .finished)
        #expect(env.fake.runs.value == 2)
        #expect(env.fake.allNodes.contains { $0.name == "partial-retire-retry.txt" })
        await env.finish()
    }

    // SHOULD 3-b: if transferRemove succeeds and removeDurableReceipt throws, a subsequent
    // discardUnconfirmed must still clean up the retired receipt without leaking it.
    @Test func discardUnconfirmedAfterReceiptDeleteFailureCleansUpRetiredReceipt() async throws {
        let env = try await Env()
        env.fake.failAfterOpen.update { $0 = true }
        try await env.upload("partial-retire-discard.txt")
        await env.manager.drainWorker()
        let id = try env.row("partial-retire-discard.txt").id
        let oldJob = try #require(env.manager.durableJobID(for: id))
        #expect(try env.row("partial-retire-discard.txt").status == .unconfirmed)

        let deletedReceipts = TestValue<[UInt64]>([])
        let shouldFailReceipt = TestValue(true)
        env.manager.removeDurableReceiptOverride = { job, _ in
            if shouldFailReceipt.value { throw SsyncClientError.io }
            deletedReceipts.update { $0.append(job) }
        }

        await env.manager.startFreshUploadFromUnconfirmed(id: id)
        await env.manager.drainWorker()
        await env.manager.drainDurableQueue()
        #expect(env.manager.durableJobID(for: id) == nil)
        #expect(deletedReceipts.value.isEmpty)

        shouldFailReceipt.update { $0 = false }
        env.manager.discardUnconfirmed(id: id)
        await env.manager.drainDurableQueue()

        #expect(env.manager.rows.isEmpty)
        #expect(deletedReceipts.value == [oldJob])
        #expect(env.fake.runs.value == 1)
        #expect(!env.fake.allNodes.contains { $0.name == "partial-retire-discard.txt" })
        await env.finish()
    }
}

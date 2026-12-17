import Foundation
import os
import SsyncIOSCore

// Test-only process boundary: no live stage descriptors or in-process owner registries.
let args = CommandLine.arguments
guard args.count == 5 else { exit(2) }
let root = URL(fileURLWithPath: args[1], isDirectory: true)
func openPaths() throws -> VaultStoragePaths {
    try VaultStoragePaths(applicationSupport: root.appendingPathComponent("Application Support"), temporary: root.appendingPathComponent("tmp"))
}
let prefs = AppPreferences(suiteName: args[2])
#if os(macOS)
if args[3] == "live" || args[3] == "cold" {
    let stop = args[4]
    let exposed = OSAllocatedUnfairLock<URL?>(initialState: nil)
    let paths = try DisposalStep.$observe.withValue({ step in
        if step.rawValue == stop { _exit(86) }
        if step == .detaching, let url = exposed.withLock({ $0 }) {
            let outside = root.appendingPathComponent(stop)
            do {
                if stop == "moved" { try FileManager.default.moveItem(at: url, to: outside) }
                if stop == "linked" { try FileManager.default.linkItem(at: url, to: outside) }
            } catch { _exit(6) }
        }
    }) { try openPaths() }
    if args[3] == "live" {
        let client = try await RealVaultClient.open(paths: paths), model = VaultViewModel(client: client, preferences: prefs)
        guard await model.unlockWithPassword("p"),
              let node = try await client.lookupExactChildren(parentId: VaultNode.rootID, name: "CanarySecretShareName.txt").first else { exit(4) }
        let exporter = TransientShareExporter(paths: paths, vault: model)
        let url = try await exporter.stage(node: node)
        if stop == "moved" || stop == "linked" {
            exposed.withLock { $0 = url }
            do { try await exporter.deleteOnCompletion(url).get() }
            catch SsyncClientError.io { _exit(86) } // Stop with the failed detach still journalled.
        } else { try await exporter.deleteOnCompletion(url).get() }
    }
    exit(5) // Expected a process stop at the requested checkpoint.
}
if args[3] == "recover", args[4] == "initial" {
    let paths = try openPaths()
    try paths.sweepShareStaging(); try paths.sweepExportStaging()
    exit(0)
}
#endif
guard ["clean", "pending"].contains(args[3]), ["initial", "retry"].contains(args[4]) else { exit(2) }
let paths = try openPaths()
guard prefs.pendingErase == (args[4] == "retry") else { exit(3) }
let client = try await RealVaultClient.open(paths: paths)
let model = VaultViewModel(client: client, preferences: prefs)
await model.resetVault()
let pending = args[3] == "pending"
guard model.eraseIncomplete == pending, prefs.pendingErase == pending else { exit(1) }

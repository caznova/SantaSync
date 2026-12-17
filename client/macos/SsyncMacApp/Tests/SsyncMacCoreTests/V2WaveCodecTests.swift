import Foundation
import Testing

@testable import SsyncMacCore

private func line(_ r: DaemonRequest) throws -> String {
    let data = try NDJSONCodec.encodeRequest(id: 7, r)
    #expect(data.last == 0x0A)
    #expect(data.dropLast().contains(0x0A) == false)
    return String(decoding: data, as: UTF8.self)
}

private func result<T: Decodable>(_ json: String, as: T.Type) throws -> T {
    let reply = "{\"id\":1,\"ok\":true,\"result\":\(json)}\n"
    guard case .response(_, let r) = try NDJSONCodec.decodeLine(Data(reply.utf8)) else {
        throw DaemonError(code: .protocol, message: "")
    }
    return try NDJSONCodec.decodeResult(T.self, from: try r.get())
}

@Suite("NDJSON V2 wave: ranged reads, exports, server stats, limits")
struct V2WaveCodecTests {
    @Test(arguments: [
        (DaemonRequest.readFileRange(id: "n1", offset: 1_048_576, length: 65_536),
         #"{"id":7,"method":"read_file_range","params":{"id":"n1","length":65536,"offset":1048576}}"#),
        (.exportNodes(ids: ["a", "b"], destDir: "/Users/me/Desktop/Out dir", jobID: "j1"),
         #"{"id":7,"method":"export_nodes","params":{"dest_dir":"/Users/me/Desktop/Out dir","ids":["a","b"],"job_id":"j1"}}"#),
        (.exportNodes(ids: ["a"], destDir: "/d", jobID: nil),
         #"{"id":7,"method":"export_nodes","params":{"dest_dir":"/d","ids":["a"]}}"#),
        (.cancelExport(jobID: "j1"), #"{"id":7,"method":"cancel_export","params":{"job_id":"j1"}}"#),
        (.cancelExport(jobID: nil), #"{"id":7,"method":"cancel_export","params":{}}"#),
        (.serverStats, #"{"id":7,"method":"server_stats","params":{}}"#),
        (.setTransferLimits(maxUploadBps: 5_242_880, maxDownloadBps: 0),
         #"{"id":7,"method":"set_transfer_limits","params":{"max_download_bps":0,"max_upload_bps":5242880}}"#),
    ])
    func encodesExactLine(request: DaemonRequest, expected: String) throws {
        #expect(try line(request) == expected + "\n")
        #expect(DaemonRequest.allMethods.contains(request.method))
    }

    @Test func maintenanceMethodsAreGrouped() {
        #expect(
            Array(DaemonRequest.allMethods.drop(while: { $0 != "storage_features" }).prefix(11)) == [
                "storage_features", "checkpoint_trust", "set_checkpoint_trust", "publish_checkpoint",
                "gc_live_preview", "gc_declare_fresh",
                "gc_declare_discard_exact", "managed_sweep_pending", "managed_sweep_preview", "managed_sweep_confirm",
                "managed_sweep_cancel",
            ])
    }

    @Test func descriptionHidesExportPaths() throws {
        let r = DaemonRequest.exportNodes(ids: ["x"], destDir: "/SECRET", jobID: nil)
        #expect(!r.description.contains("SECRET"))
    }

    @Test func decodesFileRange() throws {
        let b64 = Data("hello".utf8).base64EncodedString()
        let r = try result(
            #"{"data_b64":"\#(b64)","offset":10,"size":15,"mime":"video/mp4","eof":true}"#, as: FileRangeResult.self)
        #expect(r.data == Data("hello".utf8))
        #expect(r.offset == 10 && r.size == 15 && r.eof && r.mime == "video/mp4")
        let bad = FileRangeResult(dataB64: "%%%", offset: 0, size: 0, mime: "", eof: true)
        #expect(bad.data.isEmpty)
    }

    @Test func decodesExportResults() throws {
        let r = try result(
            #"{"job_id":"j","exported_files":3,"created_dirs":1,"bytes_written":300}"#, as: ExportNodesResult.self)
        #expect(r == ExportNodesResult(jobID: "j", exportedFiles: 3, createdDirs: 1, bytesWritten: 300))
        #expect(try result(#"{"cancelled":true}"#, as: CancelExportResult.self).cancelled)
    }

    @Test func decodesServerStats() throws {
        let s = try result(
            #"{"protocol":"1","server_version":"0.9","vault_initialized":true,"blob_count":2,"blob_bytes":20,"log_head":5,"log_bytes":50,"disk_free_bytes":250,"disk_total_bytes":1000,"disk_warning":true,"last_scrub_ms":1700000000000,"scrub_corrupt_count":1}"#,
            as: ServerStats.self)
        #expect(s.protocol == 1, "protocol may arrive as a string")
        #expect(s.blobCount == 2 && s.blobBytes == 20 && s.logHead == 5)
        #expect(s.diskUsedFraction == 0.75)
        #expect(s.diskWarning == true && s.scrubCorruptCount == 1)
        #expect(s.lastScrub == Date(timeIntervalSince1970: 1_700_000_000))

        let minimal = try result(
            #"{"protocol":1,"server_version":"","vault_initialized":false,"blob_count":0,"blob_bytes":0,"log_head":0,"log_bytes":0}"#,
            as: ServerStats.self)
        #expect(minimal.diskUsedFraction == nil && minimal.lastScrub == nil && minimal.diskWarning == nil)
    }

    @Test func decodesTransferLimitsAndStatusLimits() throws {
        let l = try result(#"{"max_upload_bps":10,"max_download_bps":20}"#, as: TransferLimits.self)
        #expect(l == TransferLimits(maxUploadBps: 10, maxDownloadBps: 20))
        let s = try result(
            #"{"vault_state":"unlocked","mounted":false,"mount_path":null,"server_url":null,"device_name":null,"head_seq":1,"pending_uploads":0,"syncing":false,"max_upload_bps":5242880,"max_download_bps":0}"#,
            as: DaemonStatus.self)
        #expect(s.maxUploadBps == 5_242_880 && s.maxDownloadBps == 0)
    }

    @Test func decodesExportProgressEvent() throws {
        let line =
            #"{"event":"export_progress","data":{"job_id":"j","phase":"exporting","files_done":1,"files_total":4,"bytes_done":5,"bytes_total":10,"bytes_per_second":2.5,"file_name":"a.jpg","message":null}}"#
        guard case .event(.exportProgress(let p)) = try NDJSONCodec.decodeLine(Data((line + "\n").utf8)) else {
            Issue.record("expected export_progress")
            return
        }
        #expect(p.jobID == "j" && p.phase == .exporting && p.filesDone == 1 && p.filesTotal == 4)
        #expect(p.bytesDone == 5 && p.bytesTotal == 10 && p.bytesPerSecond == 2.5 && p.fileName == "a.jpg")
        #expect(p.phase.isActive && !ExportPhase.done.isActive)
        #expect(DaemonEvent.exportProgress(p).name == "export_progress")
    }

    @Test func dragPayloadRoundTripsAndRejectsOtherText() {
        let s = NodeDragPayload.encode(["a", "b"])
        #expect(NodeDragPayload.decode(s) == ["a", "b"])
        #expect(NodeDragPayload.decode("hello") == nil)
        #expect(NodeDragPayload.decode(NodeDragPayload.prefix) == nil)
    }

    @Test func moveValidation() {
        let folder = VaultNode.fixture(id: "F", parent: VaultNode.rootID, kind: .dir)
        let file = VaultNode.fixture(id: "x", parent: "F")
        #expect(MoveValidation.problem(moving: [], into: "F") != nil)
        #expect(MoveValidation.problem(moving: [folder], into: "F") != nil, "into itself")
        #expect(MoveValidation.problem(moving: [folder], into: "G", targetPath: ["F", "G"]) != nil, "into a child")
        #expect(MoveValidation.problem(moving: [file], into: "F") != nil, "already there")
        #expect(MoveValidation.problem(moving: [file], into: VaultNode.rootID) == nil)
        #expect(MoveValidation.problem(moving: [folder, file], into: "G", targetPath: ["G"]) == nil)
    }

    @Test func bandwidthPresets() {
        #expect(TransferBandwidthLimit(bps: 0) == .unlimited)
        #expect(TransferBandwidthLimit(bps: 10_485_760) == .mb10)
        #expect(TransferBandwidthLimit(bps: 123) == .unlimited)
    }

    @Test func previewableKinds() {
        #expect(VaultNode.fixture(id: "p", name: "a.PDF", mime: "application/pdf").isPDF)
        #expect(VaultNode.fixture(id: "p", name: "a.pdf", mime: "").isPDF)
        #expect(VaultNode.fixture(id: "p", name: "a.MOV", mime: "video/quicktime").fileExtension == "mov")
        #expect(!VaultNode.fixture(id: "d", kind: .dir).isPreviewable)
    }
}

extension VaultNode {
    static func fixture(
        id: String, parent: String = VaultNode.rootID, name: String? = nil, kind: NodeKind = .file,
        mime: String = "text/plain"
    ) -> VaultNode {
        let n = name ?? "\(id).txt"
        let json =
            #"{"id":"\#(id)","parent_id":"\#(parent)","name":"\#(n)","display_name":"\#(n)","kind":"\#(kind.rawValue)","size":10,"mtime_ms":1700000000000,"mime":"\#(mime)","width":0,"height":0,"duration_ms":0,"taken_at_ms":null,"has_thumb":false,"pin":"none","local":"none"}"#
        return try! JSONDecoder().decode(VaultNode.self, from: Data(json.utf8))
    }
}

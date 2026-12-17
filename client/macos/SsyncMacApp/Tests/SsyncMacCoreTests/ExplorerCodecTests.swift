import Foundation
import Testing

@testable import SsyncMacCore

private func line(_ r: DaemonRequest) throws -> String {
    let data = try NDJSONCodec.encodeRequest(id: 5, r)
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

private let nodeJSON =
    #"{"id":"n1","parent_id":"p1","name":"a.txt","display_name":"a.txt","kind":"file","size":3,"mtime_ms":1700000000000,"mime":"text/plain","width":0,"height":0,"duration_ms":0,"taken_at_ms":null,"has_thumb":false,"pin":"none","local":"none"}"#

@Suite("NDJSON explorer requests")
struct ExplorerRequestTests {
    @Test(arguments: [
        (DaemonRequest.checkUploadConflicts(localPaths: ["/a", "/b c"], parentID: "p1", remoteDir: nil),
         #"{"id":5,"method":"check_upload_conflicts","params":{"local_paths":["/a","/b c"],"parent_id":"p1","sync":false}}"#),
        (.checkUploadConflicts(localPaths: [], parentID: nil, remoteDir: "/Inbox", sync: true),
         #"{"id":5,"method":"check_upload_conflicts","params":{"local_paths":[],"remote_dir":"/Inbox","sync":true}}"#),
        (.uploadFile(
            localPath: "/a", parentID: "p1", remoteDir: nil, relativePath: "d/a", conflictPolicy: .keepBoth,
            thumbnails: true, jobID: "j1"),
         #"{"id":5,"method":"upload_file","params":{"conflict_policy":"keep_both","job_id":"j1","local_path":"/a","parent_id":"p1","relative_path":"d/a","thumbnails":true}}"#),
        (.uploadFile(
            localPath: "/a", parentID: nil, remoteDir: "/R", relativePath: nil, conflictPolicy: .overwrite,
            thumbnails: false, jobID: "j2"),
         #"{"id":5,"method":"upload_file","params":{"conflict_policy":"overwrite","job_id":"j2","local_path":"/a","remote_dir":"/R","thumbnails":false}}"#),
        (.uploadFile(
            localPath: "/a", parentID: "p", remoteDir: nil, relativePath: nil, conflictPolicy: .skip,
            thumbnails: false, jobID: "j3"),
         #"{"id":5,"method":"upload_file","params":{"conflict_policy":"skip","job_id":"j3","local_path":"/a","parent_id":"p","thumbnails":false}}"#),
        (.cancelUpload(jobID: "j1"), #"{"id":5,"method":"cancel_upload","params":{"job_id":"j1"}}"#),
        (.cancelUpload(jobID: nil), #"{"id":5,"method":"cancel_upload","params":{}}"#),
        (.createFolder(parentID: "p1", name: "New \"Folder\""),
         #"{"id":5,"method":"create_folder","params":{"name":"New \"Folder\"","parent_id":"p1"}}"#),
        (.renameNode(id: "n1", newName: "b.txt"),
         #"{"id":5,"method":"rename_node","params":{"id":"n1","new_name":"b.txt"}}"#),
        (.deleteNodes(ids: ["n1", "n2"]), #"{"id":5,"method":"delete_nodes","params":{"ids":["n1","n2"]}}"#),
        (.moveNodes(ids: ["n1"], targetParentID: "p2"),
         #"{"id":5,"method":"move_nodes","params":{"ids":["n1"],"target_parent_id":"p2"}}"#),
    ])
    func encodes(_ r: DaemonRequest, _ expected: String) throws {
        #expect(try line(r) == expected + "\n")
    }

    @Test func newMethodsAreListedAndDescriptionsHideArguments() {
        let new = [
            "check_upload_conflicts", "upload_file", "cancel_upload", "create_folder", "rename_node", "delete_nodes",
            "move_nodes",
        ]
        for m in new { #expect(DaemonRequest.allMethods.contains(m)) }
        let r = DaemonRequest.renameNode(id: "n1", newName: "secret-name.txt")
        #expect(r.description == "DaemonRequest(rename_node)")
        #expect(!"\(DaemonRequest.checkUploadConflicts(localPaths: ["/Users/me/x"], parentID: nil, remoteDir: nil))"
            .contains("/Users"))
    }

    @Test func changePasswordWithCurrentPassword() throws {
        let r = DaemonRequest.changePassword(auth: .currentPassword("old pw"), newPassword: "new\"pw")
        #expect(
            try line(r)
                == #"{"id":5,"method":"change_password","params":{"current_password":"old pw","new_password":"new\"pw"}}"#
                + "\n")
        #expect(r.method == "change_password")
    }

    @Test func changePasswordWithRecoveryKey() throws {
        let r = DaemonRequest.changePassword(auth: .recoveryKey("ABCD-EFGH"), newPassword: "n3w")
        #expect(
            try line(r)
                == #"{"id":5,"method":"change_password","params":{"new_password":"n3w","recovery_key":"ABCD-EFGH"}}"#
                + "\n")
    }

    @Test func changePasswordIsListedAndDescriptionHidesSecrets() {
        #expect(DaemonRequest.allMethods.contains("change_password"))
        #expect(DaemonRequest.allMethods.contains("change_password"))
        for r in [
            DaemonRequest.changePassword(auth: .currentPassword("OLD-SECRET"), newPassword: "NEW-SECRET"),
            .changePassword(auth: .recoveryKey("RK-SECRET"), newPassword: "NEW-SECRET"),
        ] {
            #expect(r.description == "DaemonRequest(change_password)")
            #expect(!"\(r)".contains("SECRET"))
        }
    }

    @Test func rotateRecoveryKeyEncodesAndRedactsSecrets() throws {
        #expect(DaemonRequest.allMethods.contains("rotate_recovery_key"))
        let byPw = DaemonRequest.rotateRecoveryKey(auth: .currentPassword("pw\"1"))
        #expect(
            try line(byPw)
                == #"{"id":5,"method":"rotate_recovery_key","params":{"current_password":"pw\"1"}}"# + "\n")
        let byRk = DaemonRequest.rotateRecoveryKey(auth: .recoveryKey("ABCD-EFGH"))
        #expect(
            try line(byRk)
                == #"{"id":5,"method":"rotate_recovery_key","params":{"recovery_key":"ABCD-EFGH"}}"# + "\n")
        for r in [byPw, byRk] {
            #expect(r.description == "DaemonRequest(rotate_recovery_key)")
            #expect(!"\(r)".contains("pw"))
            #expect(!"\(r)".contains("ABCD"))
        }
    }

    @Test func arrayValuesEscape() throws {
        let s = try line(.deleteNodes(ids: ["a\"b", "c\\d"]))
        #expect(s.contains(#"["a\"b","c\\d"]"#))
    }
}

@Suite("NDJSON explorer results")
struct ExplorerResultTests {
    @Test func conflictCheck() throws {
        let json =
            #"{"parent_id":"p1","total_files":2,"total_bytes":300,"items":[{"local_path":"/l/a.txt","relative_path":"a.txt","size":100,"mtime_ms":1700000000000,"kind":"file"},{"local_path":"/l/d/b.txt","relative_path":"d/b.txt","size":200,"mtime_ms":1700000001000,"kind":"file"}],"conflicts":[{"local_path":"/l/a.txt","relative_path":"a.txt","local_size":100,"local_mtime_ms":1700000000000,"local_kind":"file","conflict_kind":"same_name","likely_identical":true,"existing":\#(nodeJSON)}]}"#
        let r = try result(json, as: UploadConflictCheckResult.self)
        #expect(r.parentID == "p1" && r.totalFiles == 2 && r.totalBytes == 300)
        #expect(r.items.map(\.fileName) == ["a.txt", "b.txt"])
        #expect(r.items[1].relativePath == "d/b.txt" && r.items[1].kind == .file && r.items[1].id == "/l/d/b.txt")
        let c = try #require(r.conflicts.first)
        #expect(c.conflictKind == .sameName && c.likelyIdentical && c.existing.id == "n1")
        #expect(c.localModified == Date(timeIntervalSince1970: 1_700_000_000))
        #expect(c.allowedPolicies == [.skip, .overwrite, .keepBoth])
    }

    @Test func conflictCheckNullParentAndKindMismatch() throws {
        let json =
            #"{"parent_id":null,"total_files":0,"total_bytes":0,"items":[],"conflicts":[{"local_path":"/l/x","relative_path":"x","local_size":0,"local_mtime_ms":0,"local_kind":"dir","conflict_kind":"kind_mismatch","likely_identical":false,"existing":\#(nodeJSON)}]}"#
        let r = try result(json, as: UploadConflictCheckResult.self)
        #expect(r.parentID == nil)
        #expect(r.conflicts[0].conflictKind == .kindMismatch && r.conflicts[0].localKind == .dir)
        #expect(r.conflicts[0].allowedPolicies == [.skip])
    }

    @Test(arguments: [("uploaded", UploadFileResult.Status.uploaded), ("overwritten", .overwritten), ("skipped", .skipped)])
    func uploadFile(_ raw: String, _ status: UploadFileResult.Status) throws {
        let r = try result(#"{"job_id":"j1","status":"\#(raw)","node":\#(nodeJSON),"head_seq":44}"#, as: UploadFileResult.self)
        #expect(r.jobID == "j1" && r.status == status && r.node.displayName == "a.txt" && r.headSeq == 44)
    }

    @Test func smallResults() throws {
        #expect(try result(#"{"cancelled":true}"#, as: CancelUploadResult.self).cancelled)
        #expect(!(try result(#"{"cancelled":false}"#, as: CancelUploadResult.self).cancelled))
        let d = try result(#"{"deleted_count":3,"head_seq":9}"#, as: DeleteNodesResult.self)
        #expect(d.deletedCount == 3 && d.headSeq == 9)
        let m = try result(#"{"moved_count":2,"head_seq":10}"#, as: MoveNodesResult.self)
        #expect(m.movedCount == 2 && m.headSeq == 10)
        let n = try result(nodeJSON, as: VaultNode.self)
        #expect(n.id == "n1")
    }

    @Test func uploadProgressFileNameAndCancelled() throws {
        let reply =
            #"{"event":"upload_progress","data":{"job_id":"j","phase":"cancelled","files_done":0,"files_total":1,"bytes_done":5,"bytes_total":10,"bytes_per_second":0,"message":null,"file_name":"a.jpg"}}"#
        guard case .event(.uploadProgress(let p)) = try NDJSONCodec.decodeLine(Data((reply + "\n").utf8)) else {
            Issue.record("wrong line"); return
        }
        #expect(p.phase == .cancelled && !p.isActive && !p.phase.isActive)
        #expect(p.fileName == "a.jpg")
    }

    @Test func conflictPolicyLabels() {
        #expect(ConflictPolicy.skip.label == "Skip")
        #expect(ConflictPolicy.overwrite.label == "Overwrite")
        #expect(ConflictPolicy.keepBoth.label == "Keep Both")
        #expect(ConflictPolicy(rawValue: "keep_both") == .keepBoth)
    }
}

@Suite("Explorer models")
struct ExplorerModelTests {
    @Test func transferStatusFlags() {
        #expect(TransferStatus.queued.isPending && !TransferStatus.queued.isActive)
        #expect(TransferStatus.uploading.isActive && !TransferStatus.uploading.isFinished)
        #expect(TransferStatus.completed(overwritten: true).isFinished)
        #expect(TransferStatus.failed("x").isIssue && TransferStatus.failed("x").canRetry)
        #expect(TransferStatus.cancelled.canRetry)
        #expect(!TransferStatus.completed(overwritten: false).canRetry)
        #expect(!TransferStatus.skipped.canRetry)
    }
}

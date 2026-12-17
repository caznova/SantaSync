import Foundation
import Testing

@testable import SsyncMacCore

private func line(_ r: DaemonRequest, id: UInt64 = 7) throws -> String {
    let data = try NDJSONCodec.encodeRequest(id: id, r)
    #expect(data.last == 0x0A)
    #expect(data.dropLast().contains(0x0A) == false, "exactly one newline, at the end")
    return String(decoding: data, as: UTF8.self)
}

@Suite("NDJSON requests")
struct RequestEncodingTests {
    @Test func allMethodsHaveDistinctNames() {
        #expect(DaemonRequest.allMethods.count == 72)
        #expect(Set(DaemonRequest.allMethods).count == 72)
    }

    @Test(arguments: [
        (DaemonRequest.status, #"{"id":7,"method":"status","params":{}}"#),
        (.probeServer(url: "https://s.example/x", token: "t0k"),
         #"{"id":7,"method":"probe_server","params":{"token":"t0k","url":"https://s.example/x"}}"#),
        (.initVault(url: "https://s", token: "t", deviceName: "Mac", password: "pw"),
         #"{"id":7,"method":"init_vault","params":{"device_name":"Mac","password":"pw","token":"t","url":"https://s"}}"#),
        (.configureAndJoin(url: "https://s", token: "t", deviceName: "Mac", password: "pw"),
         #"{"id":7,"method":"configure_and_join","params":{"device_name":"Mac","password":"pw","token":"t","trust_checkpoint":false,"url":"https://s"}}"#),
        (.configureAndJoin(url: "https://s", token: "t", deviceName: "Mac", password: "pw", trustCheckpoint: true),
         #"{"id":7,"method":"configure_and_join","params":{"device_name":"Mac","password":"pw","token":"t","trust_checkpoint":true,"url":"https://s"}}"#),
        (.unlockPassword(password: "pw", mountPath: "/Users/me/sSync", autoMount: true),
         #"{"id":7,"method":"unlock_password","params":{"auto_mount":true,"mount_mode":"folder","mount_path":"/Users/me/sSync","password":"pw"}}"#),
        (.unlockPassword(password: "pw", mountPath: "/m", autoMount: true, mountMode: .drive),
         #"{"id":7,"method":"unlock_password","params":{"auto_mount":true,"mount_mode":"drive","mount_path":"/m","password":"pw"}}"#),
        (.unlockRecoveryKey(recoveryKey: "RK", mountPath: "/m", autoMount: false),
         #"{"id":7,"method":"unlock_recovery_key","params":{"auto_mount":false,"mount_mode":"folder","mount_path":"/m","recovery_key":"RK"}}"#),
        (.unlockRecoveryKey(recoveryKey: "RK", mountPath: "/m", autoMount: false, mountMode: .drive),
         #"{"id":7,"method":"unlock_recovery_key","params":{"auto_mount":false,"mount_mode":"drive","mount_path":"/m","recovery_key":"RK"}}"#),
        (.unlockSessionKey(sessionKeyB64: "a2V5", mountPath: "/m", autoMount: true),
         #"{"id":7,"method":"unlock_session_key","params":{"auto_mount":true,"mount_mode":"folder","mount_path":"/m","session_key_b64":"a2V5"}}"#),
        (.unlockSessionKey(sessionKeyB64: "a2V5", mountPath: "/m", autoMount: true, mountMode: .drive),
         #"{"id":7,"method":"unlock_session_key","params":{"auto_mount":true,"mount_mode":"drive","mount_path":"/m","session_key_b64":"a2V5"}}"#),
        (.exportSessionKey, #"{"id":7,"method":"export_session_key","params":{}}"#),
        (.mount(mountPath: "/m"), #"{"id":7,"method":"mount","params":{"mount_mode":"folder","mount_path":"/m"}}"#),
        (.mount(mountPath: "/m", mountMode: .folder),
         #"{"id":7,"method":"mount","params":{"mount_mode":"folder","mount_path":"/m"}}"#),
        (.mount(mountPath: "/m", mountMode: .drive),
         #"{"id":7,"method":"mount","params":{"mount_mode":"drive","mount_path":"/m"}}"#),
        (.unmount, #"{"id":7,"method":"unmount","params":{}}"#),
        (.syncNow, #"{"id":7,"method":"sync_now","params":{}}"#),
        (.importFolder(localPath: "/Users/me/Photos", remoteDir: "/Photos", thumbnails: true, jobs: 4),
         #"{"id":7,"method":"import_folder","params":{"jobs":4,"local_path":"/Users/me/Photos","remote_dir":"/Photos","thumbnails":true}}"#),
        (.flushUploads, #"{"id":7,"method":"flush_uploads","params":{}}"#),
        (.storageStats, #"{"id":7,"method":"storage_stats","params":{}}"#),
        (.clearCache, #"{"id":7,"method":"clear_cache","params":{}}"#),
        (.lock, #"{"id":7,"method":"lock","params":{}}"#),
        (.reset, #"{"id":7,"method":"reset","params":{}}"#),
        (.shutdown, #"{"id":7,"method":"shutdown","params":{}}"#),
    ])
    func encodesExactLine(request: DaemonRequest, expected: String) throws {
        #expect(try line(request) == expected + "\n")
        #expect(DaemonRequest.allMethods.contains(request.method))
    }

    @Test func largeIDsAndUnicodeSurvive() throws {
        let l = try line(.unlockPassword(password: "pä\"ss\\\n", mountPath: "/Volumes/Ünï", autoMount: false), id: .max)
        let obj = try JSONSerialization.jsonObject(with: Data(l.utf8)) as! [String: Any]
        #expect((obj["id"] as! NSNumber).uint64Value == .max)
        let params = obj["params"] as! [String: Any]
        #expect(params["password"] as? String == "pä\"ss\\\n")
        #expect(params["mount_path"] as? String == "/Volumes/Ünï")
    }

    @Test func descriptionNeverContainsSecrets() {
        let reqs: [DaemonRequest] = [
            .probeServer(url: "u", token: "SECRET1"),
            .initVault(url: "u", token: "SECRET1", deviceName: "d", password: "SECRET2"),
            .unlockPassword(password: "SECRET2", mountPath: "/m", autoMount: true),
            .unlockRecoveryKey(recoveryKey: "SECRET3", mountPath: "/m", autoMount: true),
            .unlockSessionKey(sessionKeyB64: "SECRET4", mountPath: "/m", autoMount: true),
            .changePassword(auth: .currentPassword("SECRET5"), newPassword: "SECRET6"),
            .changePassword(auth: .recoveryKey("SECRET7"), newPassword: "SECRET8"),
        ]
        for r in reqs {
            #expect(!r.description.contains("SECRET"))
            #expect(!String(describing: r).contains("SECRET"))
        }
    }
}

@Suite("NDJSON responses")
struct ResponseDecodingTests {
    private func result<T: Decodable>(_ json: String, as: T.Type) throws -> T {
        let reply = "{\"id\": 42, \"ok\": true, \"result\": \(json)}\n"
        guard case .response(let id, let r) = try NDJSONCodec.decodeLine(Data(reply.utf8)) else {
            Issue.record("not a response")
            throw DaemonError(code: .protocol, message: "")
        }
        #expect(id == 42)
        return try NDJSONCodec.decodeResult(T.self, from: try r.get())
    }

    @Test func status() throws {
        let s = try result(
            #"{"vault_state":"unlocked","mounted":true,"mount_path":"/Users/me/sSync","server_url":"https://s","device_name":"Mac","head_seq":99,"pending_uploads":3,"syncing":true,"storage":{"pinned_bytes":1,"cache_bytes":2,"thumb_bytes":3,"index_bytes":4}}"#,
            as: DaemonStatus.self)
        #expect(s.vaultState == .unlocked)
        #expect(s.mounted && s.syncing)
        #expect(s.mountPath == "/Users/me/sSync")
        #expect(s.headSeq == 99 && s.pendingUploads == 3)
        #expect(s.storage == StorageStats(pinnedBytes: 1, cacheBytes: 2, thumbBytes: 3, indexBytes: 4))
        #expect(s.storage?.totalBytes == 10)

        let n = try result(
            #"{"vault_state":"not_configured","mounted":false,"mount_path":null,"server_url":null,"device_name":null,"head_seq":0,"pending_uploads":0,"syncing":false}"#,
            as: DaemonStatus.self)
        #expect(n.vaultState == .notConfigured && n.storage == nil && n.serverURL == nil)
    }

    @Test func probeAcceptsStringOrNumber() throws {
        let a = try result(#"{"protocol":"ssync/1","server_version":"1.2.3","vault_initialized":false}"#, as: ProbeResult.self)
        #expect(a.protocol == "ssync/1" && a.serverVersion == "1.2.3" && !a.vaultInitialized)
        let b = try result(#"{"protocol":1,"server_version":"1","vault_initialized":true}"#, as: ProbeResult.self)
        #expect(b.protocol == "1" && b.vaultInitialized)
    }

    @Test func everyResultType() throws {
        #expect(try result(#"{"recovery_key":"RK","vault_id":"V"}"#, as: InitVaultResult.self)
            == InitVaultResult(recoveryKey: "RK", vaultID: "V"))
        #expect(try result(#"{"head_seq":5}"#, as: JoinResult.self).headSeq == 5)
        #expect(try result(#"{"mounted":true,"mount_path":"/m","head_seq":8}"#, as: UnlockResult.self)
            == UnlockResult(mounted: true, mountPath: "/m", headSeq: 8))
        #expect(try result(#"{"mounted":false,"mount_path":null,"head_seq":8}"#, as: UnlockResult.self).mountPath == nil)
        #expect(try result(#"{"session_key_b64":"QUJD"}"#, as: SessionKeyResult.self).sessionKeyB64 == "QUJD")
        #expect(try result(#"{"mounted":true,"mount_path":"/m"}"#, as: MountResult.self).mounted)
        #expect(try result(#"{"mounted":false}"#, as: UnmountResult.self).mounted == false)
        #expect(try result(#"{"head_seq":3,"applied_records":2,"rejected_records":1,"changed":true}"#, as: SyncResult.self)
            == SyncResult(headSeq: 3, appliedRecords: 2, rejectedRecords: 1, changed: true))
        #expect(
            try result(
                #"{"job_id":"j","imported_files":1,"unchanged_files":2,"created_directories":3,"failed_count":4,"skipped_count":5}"#,
                as: ImportResult.self)
                == ImportResult(
                    jobID: "j", importedFiles: 1, unchangedFiles: 2, createdDirectories: 3, failedCount: 4,
                    skippedCount: 5))
        #expect(try result(#"{"flushed_files":2,"head_seq":9}"#, as: FlushResult.self) == FlushResult(flushedFiles: 2, headSeq: 9))
        #expect(try result(#"{"pinned_bytes":1,"cache_bytes":2,"thumb_bytes":3,"index_bytes":4}"#, as: StorageStats.self).totalBytes == 10)
        #expect(try result(#"{"freed_bytes":77}"#, as: ClearCacheResult.self).freedBytes == 77)
        #expect(try result(#"{"locked":true}"#, as: LockResult.self).locked)
        #expect(try result(#"{"reset":true}"#, as: ResetResult.self).reset)
        #expect(try result(#"{"ok":true}"#, as: ShutdownResult.self).ok)
    }

    @Test func unknownFieldsAreIgnored() throws {
        #expect(try result(#"{"locked":true,"extra":[1,2]}"#, as: LockResult.self).locked)
    }

    @Test func malformedResultIsProtocolError() throws {
        #expect(throws: DaemonError.self) { try result(#"{"lockd":true}"#, as: LockResult.self) }
        do {
            _ = try result(#"{"head_seq":"x"}"#, as: JoinResult.self)
        } catch let e as DaemonError {
            #expect(e.code == .protocol)
        }
    }

    @Test(arguments: DaemonErrorCode.allKnown)
    func errorReply(code: DaemonErrorCode) throws {
        let l = #"{"id":3,"ok":false,"error":{"code":"\#(code.rawValue)","message":"msg"}}"#
        guard case .response(3, .failure(let e)) = try NDJSONCodec.decodeLine(Data(l.utf8)) else {
            Issue.record("expected error response")
            return
        }
        #expect(e.code == code)
        #expect(e.message == "msg")
        #expect(DaemonErrorCode(rawValue: code.rawValue) == code)
        #expect(!(e.errorDescription ?? "").isEmpty)
    }

    @Test func conflictErrorIsDecodedWithActionableMessage() throws {
        let line = #"{"id":1,"ok":false,"error":{"code":"conflict","message":"conflict"}}"#
        guard case .response(_, .failure(let error)) = try NDJSONCodec.decodeLine(Data(line.utf8)) else {
            Issue.record("expected conflict failure")
            return
        }
        #expect(error.code == .conflict)
        #expect(error.code.rawValue == "conflict")
        #expect(UserMessages.describe(error).contains("Review the vault state"))
        #expect(!UserMessages.describe(error).contains("helper reported an error"))
    }

    @Test func allSeventeenErrorCodes() {
        #expect(DaemonErrorCode.allKnown.map(\.rawValue) == [
            "not_configured", "locked", "wrong_password", "network", "unauthorized", "protocol", "not_found",
            "invalid_argument", "corrupt", "no_space", "io", "cancelled", "mount_failed", "already_mounted", "internal",
            "forbidden", "conflict", "policy_blocked", "upload_busy", "rate_limited",
        ])
    }

    // MARK: upload_busy (typed `429 upload_busy` with the server's Retry-After)

    @Test func uploadBusyReplyIsTypedAndCarriesRetryAfter() throws {
        let line = #"{"id":9,"ok":false,"error":{"code":"upload_busy","message":"upload busy","retry_after_ms":1000}}"#
        guard case .response(9, .failure(let e)) = try NDJSONCodec.decodeLine(Data(line.utf8)) else {
            Issue.record("expected upload_busy failure")
            return
        }
        #expect(e.code == .uploadBusy && e.code.rawValue == "upload_busy")
        #expect(e.message == "upload busy" && e.retryAfterMs == 1000)
        let text = UserMessages.describe(e)
        #expect(text.contains("busy with other uploads") && text.contains("retry after 1 s"))
        // Never presented as a connectivity fault, a helper bug or a cancelled transfer.
        #expect(!text.contains("cannot be reached") && !text.contains("helper reported an error") && !text.contains("Cancelled"))
    }

    @Test func rateLimitedReplyIsTypedAndCarriesRetryAfter() throws {
        let line = #"{"id":10,"ok":false,"error":{"code":"rate_limited","message":"rate limited","retry_after_ms":2000}}"#
        guard case .response(10, .failure(let e)) = try NDJSONCodec.decodeLine(Data(line.utf8)) else {
            Issue.record("expected rate_limited failure")
            return
        }
        #expect(e.code == .rateLimited && e.code.rawValue == "rate_limited")
        #expect(e.message == "rate limited" && e.retryAfterMs == 2000)
        let text = UserMessages.describe(e)
        #expect(text.contains("rate limiting requests") && text.contains("retry after 2 s"))
        #expect(!text.contains("busy with other uploads"))

        let noDelay = DaemonError(code: .rateLimited, message: "rate limited")
        #expect(noDelay.retryAfterMs == nil)
        #expect(UserMessages.describe(noDelay).contains("rate limiting requests"))
        #expect(!UserMessages.describe(noDelay).contains("retry after"))
    }

    @Test(arguments: [
        "{\"code\":\"upload_busy\",\"message\":\"upload busy\"}",  // no delay stated (a raw literal ending in a quote would lose it to `""#`)
        #"{"code":"upload_busy","message":"upload busy","retry_after_ms":null}"#,
        #"{"code":"upload_busy","message":"upload busy","retry_after_ms":"1000"}"#,
        #"{"code":"upload_busy","message":"upload busy","retry_after_ms":true}"#,
        #"{"code":"upload_busy","message":"upload busy","retry_after_ms":-5}"#,
        #"{"code":"upload_busy","message":"upload busy","retry_after_ms":1.5}"#,
        #"{"code":"upload_busy","message":"upload busy","retry_after_ms":1e30}"#,
        #"{"code":"network","message":"network","retry_after_ms":1000}"#,  // another code never carries one
    ])
    func retryAfterReadsAbsentUnlessAWholeNonNegativeNumberForUploadBusy(error: String) throws {
        let line = #"{"id":1,"ok":false,"error":\#(error)}"#
        guard case .response(1, .failure(let e)) = try NDJSONCodec.decodeLine(Data(line.utf8)) else {
            Issue.record("expected failure")
            return
        }
        #expect(e.retryAfterMs == nil)
        if e.code == .uploadBusy {
            let text = UserMessages.describe(e)
            #expect(text.contains("busy with other uploads") && !text.contains("retry after"))
        }
    }

    @Test(arguments: [
        "{\"code\":\"rate_limited\",\"message\":\"rate limited\"}",
        #"{"code":"rate_limited","message":"rate limited","retry_after_ms":null}"#,
        #"{"code":"rate_limited","message":"rate limited","retry_after_ms":"1000"}"#,
        #"{"code":"rate_limited","message":"rate limited","retry_after_ms":true}"#,
        #"{"code":"rate_limited","message":"rate limited","retry_after_ms":-5}"#,
        #"{"code":"rate_limited","message":"rate limited","retry_after_ms":1.5}"#,
        #"{"code":"rate_limited","message":"rate limited","retry_after_ms":1e30}"#,
    ])
    func retryAfterReadsAbsentUnlessAWholeNonNegativeNumberForRateLimited(error: String) throws {
        let line = #"{"id":1,"ok":false,"error":\#(error)}"#
        guard case .response(1, .failure(let e)) = try NDJSONCodec.decodeLine(Data(line.utf8)) else {
            Issue.record("expected failure")
            return
        }
        #expect(e.code == .rateLimited)
        #expect(e.retryAfterMs == nil)
        let text = UserMessages.describe(e)
        #expect(text.contains("rate limiting requests") && !text.contains("retry after"))
    }

    @Test func retryDelayRoundsUpToWholeUnits() {
        #expect(UserMessages.retryDelay(ms: 0) == "0 s")
        #expect(UserMessages.retryDelay(ms: 3_541_000) == "1 h 00 min")
        #expect(UserMessages.retryDelay(ms: 7_141_000) == "2 h 00 min")
        #expect(UserMessages.retryDelay(ms: 1) == "1 s")
        #expect(UserMessages.retryDelay(ms: 1000) == "1 s")
        #expect(UserMessages.retryDelay(ms: 1500) == "2 s")
        #expect(UserMessages.retryDelay(ms: 59_999) == "1 min")
        #expect(UserMessages.retryDelay(ms: 90_000) == "2 min")
        #expect(UserMessages.retryDelay(ms: 3_600_000) == "1 h 00 min")
        #expect(UserMessages.retryDelay(ms: 7_200_000) == "2 h 00 min")
        #expect(!UserMessages.retryDelay(ms: .max).isEmpty)
    }

    @Test func daemonErrorRoundTripsRetryAfterOnlyWhenPresent() throws {
        let encoder = JSONEncoder()
        let decoder = JSONDecoder()
        let busy = DaemonError(code: .uploadBusy, message: "upload busy", retryAfterMs: 1500)
        let busyJSON = String(decoding: try encoder.encode(busy), as: UTF8.self)
        #expect(busyJSON.contains(#""retry_after_ms":1500"#))
        #expect(try decoder.decode(DaemonError.self, from: try encoder.encode(busy)) == busy)
        for plain in [DaemonError(code: .uploadBusy, message: "upload busy"),
                      DaemonError(code: .network, message: "network", retryAfterMs: 1000)] {
            let json = String(decoding: try encoder.encode(plain), as: UTF8.self)
            #expect(!json.contains("retry_after_ms"))
        }
    }

    @Test func unknownErrorCodeIsKept() throws {
        let l = #"{"id":1,"ok":false,"error":{"code":"brand_new","message":""}}"#
        guard case .response(_, .failure(let e)) = try NDJSONCodec.decodeLine(Data(l.utf8)) else {
            Issue.record("expected failure")
            return
        }
        #expect(e.code == .unknown("brand_new"))
        #expect(e.code.rawValue == "brand_new")
    }

    @Test func rejectsGarbage() {
        #expect(throws: NDJSONCodec.DecodeFailure.self) { try NDJSONCodec.decodeLine(Data("not json".utf8)) }
        #expect(throws: NDJSONCodec.DecodeFailure.self) { try NDJSONCodec.decodeLine(Data("[1]".utf8)) }
        #expect(throws: NDJSONCodec.DecodeFailure.self) { try NDJSONCodec.decodeLine(Data(#"{"ok":true}"#.utf8)) }
        #expect(throws: NDJSONCodec.DecodeFailure.self) { try NDJSONCodec.decodeLine(Data(#"{"id":true,"ok":true}"#.utf8)) }
        #expect(throws: NDJSONCodec.DecodeFailure.self) { try NDJSONCodec.decodeLine(Data(#"{"id":1}"#.utf8)) }
    }

    @Test func handlesCRLF() throws {
        guard case .response(1, .success) = try NDJSONCodec.decodeLine(Data("{\"id\":1,\"ok\":true,\"result\":{}}\r\n".utf8))
        else {
            Issue.record("expected success")
            return
        }
    }
}

@Suite("NDJSON events")
struct EventDecodingTests {
    private func event(_ l: String) throws -> DaemonEvent {
        guard case .event(let e) = try NDJSONCodec.decodeLine(Data(l.utf8)) else {
            Issue.record("not an event")
            return .unknown("")
        }
        return e
    }

    @Test func stateChanged() throws {
        let e = try event(
            #"{"event":"state_changed","data":{"vault_state":"locked","mounted":false,"mount_path":null,"server_url":"https://s","device_name":"Mac","head_seq":4,"pending_uploads":1,"syncing":false}}"#)
        guard case .stateChanged(let s) = e else { Issue.record("wrong event \(e)"); return }
        #expect(s.vaultState == .locked && s.headSeq == 4 && s.pendingUploads == 1 && s.serverURL == "https://s")
        #expect(e.name == "state_changed")
    }

    @Test func syncUpdate() throws {
        let e = try event(#"{"event":"sync_update","data":{"head_seq":11,"applied_records":2,"rejected_records":0,"changed":true}}"#)
        #expect(e == .syncUpdate(SyncResult(headSeq: 11, appliedRecords: 2, rejectedRecords: 0, changed: true)))
    }

    @Test(arguments: ["preparing", "uploading", "committing", "done", "failed", "cancelled"])
    func uploadProgress(phase: String) throws {
        let e = try event(
            #"{"event":"upload_progress","data":{"job_id":"j1","phase":"\#(phase)","files_done":1,"files_total":4,"bytes_done":50,"bytes_total":200,"bytes_per_second":1024.5,"message":null}}"#)
        guard case .uploadProgress(let p) = e else { Issue.record("wrong event"); return }
        #expect(p.phase.rawValue == phase)
        #expect(p.jobID == "j1" && p.filesDone == 1 && p.filesTotal == 4 && p.bytesPerSecond == 1024.5)
        #expect(p.fraction == 0.25)
        #expect(p.isActive == !["done", "failed", "cancelled"].contains(phase))
        #expect(p.fileName == nil)
    }

    @Test func uploadProgressIntegerRate() throws {
        let e = try event(
            #"{"event":"upload_progress","data":{"job_id":"j","phase":"uploading","files_done":0,"files_total":2,"bytes_done":0,"bytes_total":0,"bytes_per_second":0,"message":"a.jpg"}}"#)
        guard case .uploadProgress(let p) = e else { Issue.record("wrong event"); return }
        #expect(p.bytesPerSecond == 0 && p.message == "a.jpg" && p.fraction == 0)
    }

    @Test func mountChanged() throws {
        #expect(try event(#"{"event":"mount_changed","data":{"mounted":true,"mount_path":"/m"}}"#)
            == .mountChanged(MountChanged(mounted: true, mountPath: "/m")))
        #expect(try event(#"{"event":"mount_changed","data":{"mounted":false,"mount_path":null}}"#)
            == .mountChanged(MountChanged(mounted: false, mountPath: nil)))
    }

    @Test func errorEvent() throws {
        #expect(try event(#"{"event":"error","data":{"code":"network","message":"timeout"}}"#)
            == .error(DaemonError(code: .network, message: "timeout")))
    }

    @Test func uploadBusyErrorEventCarriesRetryAfter() throws {
        let e = try event(#"{"event":"error","data":{"code":"upload_busy","message":"upload busy","retry_after_ms":2500}}"#)
        #expect(e == .error(DaemonError(code: .uploadBusy, message: "upload busy", retryAfterMs: 2500)))
        #expect(UserMessages.describe(DaemonError(code: .uploadBusy, message: "upload busy", retryAfterMs: 2500))
            .hasSuffix("(retry after 3 s)"))
        // Absent, null, fractional, negative, textual, boolean, or attached to another code: no delay is invented.
        for (data, expected) in [
            (#"{"code":"upload_busy","message":"upload busy"}"#, DaemonError(code: .uploadBusy, message: "upload busy")),
            (#"{"code":"upload_busy","message":"upload busy","retry_after_ms":null}"#, DaemonError(code: .uploadBusy, message: "upload busy")),
            (#"{"code":"upload_busy","message":"upload busy","retry_after_ms":1.5}"#, DaemonError(code: .uploadBusy, message: "upload busy")),
            (#"{"code":"upload_busy","message":"upload busy","retry_after_ms":-1}"#, DaemonError(code: .uploadBusy, message: "upload busy")),
            (#"{"code":"upload_busy","message":"upload busy","retry_after_ms":"1000"}"#, DaemonError(code: .uploadBusy, message: "upload busy")),
            (#"{"code":"upload_busy","message":"upload busy","retry_after_ms":true}"#, DaemonError(code: .uploadBusy, message: "upload busy")),
            (#"{"code":"network","message":"network","retry_after_ms":1000}"#, DaemonError(code: .network, message: "network")),
        ] {
            #expect(try event(#"{"event":"error","data":\#(data)}"#) == .error(expected))
        }
    }

    @Test func rateLimitedErrorEventCarriesRetryAfter() throws {
        let e = try event(#"{"event":"error","data":{"code":"rate_limited","message":"rate limited","retry_after_ms":2500}}"#)
        #expect(e == .error(DaemonError(code: .rateLimited, message: "rate limited", retryAfterMs: 2500)))
        #expect(UserMessages.describe(DaemonError(code: .rateLimited, message: "rate limited", retryAfterMs: 2500))
            .hasSuffix("(retry after 3 s)"))
        for (data, expected) in [
            (#"{"code":"rate_limited","message":"rate limited"}"#, DaemonError(code: .rateLimited, message: "rate limited")),
            (#"{"code":"rate_limited","message":"rate limited","retry_after_ms":null}"#, DaemonError(code: .rateLimited, message: "rate limited")),
            (#"{"code":"rate_limited","message":"rate limited","retry_after_ms":1.5}"#, DaemonError(code: .rateLimited, message: "rate limited")),
            (#"{"code":"rate_limited","message":"rate limited","retry_after_ms":-1}"#, DaemonError(code: .rateLimited, message: "rate limited")),
            (#"{"code":"rate_limited","message":"rate limited","retry_after_ms":"1000"}"#, DaemonError(code: .rateLimited, message: "rate limited")),
            (#"{"code":"rate_limited","message":"rate limited","retry_after_ms":true}"#, DaemonError(code: .rateLimited, message: "rate limited")),
        ] {
            #expect(try event(#"{"event":"error","data":\#(data)}"#) == .error(expected))
        }
    }

    @Test func unknownEventIsTolerated() throws {
        #expect(try event(#"{"event":"future_thing","data":{"x":1}}"#) == .unknown("future_thing"))
    }
}

@Suite("Line buffer")
struct LineBufferTests {
    @Test func splitsAcrossChunks() {
        var b = LineBuffer()
        #expect(b.append(Data("{\"a\":".utf8)).isEmpty)
        let lines = b.append(Data("1}\n{\"b\":2}\n\n{\"c\"".utf8))
        #expect(lines.map { String(decoding: $0, as: UTF8.self) } == [#"{"a":1}"#, #"{"b":2}"#])
        #expect(b.append(Data(":3}\n".utf8)).map { String(decoding: $0, as: UTF8.self) } == [#"{"c":3}"#])
    }

    @Test func dropsOversizedLine() {
        var b = LineBuffer(maxLineLength: 8)
        #expect(b.append(Data("0123456789".utf8)).isEmpty)
        #expect(b.append(Data("ab\n".utf8)).map { String(decoding: $0, as: UTF8.self) } == ["ab"])
    }
}

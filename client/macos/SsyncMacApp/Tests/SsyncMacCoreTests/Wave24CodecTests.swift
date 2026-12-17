import Foundation
import Testing

@testable import SsyncMacCore

private func line(_ r: DaemonRequest) throws -> String {
    let data = try NDJSONCodec.encodeRequest(id: 9, r)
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

private let root = VaultNode.rootID

private let nodeJSON =
    #"{"id":"a1","parent_id":"00000000000000000000000000000000","name":"IMG_1.HEIC","display_name":"IMG_1.HEIC","kind":"file","size":4096,"mtime_ms":1700000000123,"mime":"image/heic","width":4032,"height":3024,"duration_ms":0,"taken_at_ms":1699999999000,"has_thumb":true,"pin":"inherited","local":"partial"}"#

@Suite("NDJSON wave 24 requests")
struct Wave24RequestTests {
    @Test(arguments: [
        (DaemonRequest.listChildren(parentID: root, sort: .name, descending: false, offset: 0, limit: 200),
         #"{"id":9,"method":"list_children","params":{"descending":false,"limit":200,"offset":0,"parent_id":"00000000000000000000000000000000","sort":"name"}}"#),
        (.listChildren(parentID: "p", sort: .mtime, descending: true, offset: 200, limit: 50),
         #"{"id":9,"method":"list_children","params":{"descending":true,"limit":50,"offset":200,"parent_id":"p","sort":"mtime"}}"#),
        (.listChildren(parentID: "p", sort: .size, descending: false, offset: 1, limit: 2),
         #"{"id":9,"method":"list_children","params":{"descending":false,"limit":2,"offset":1,"parent_id":"p","sort":"size"}}"#),
        (.listChildren(parentID: "p", sort: .takenAt, descending: true, offset: 0, limit: 1),
         #"{"id":9,"method":"list_children","params":{"descending":true,"limit":1,"offset":0,"parent_id":"p","sort":"taken_at"}}"#),
        (.getNode(id: "n1"), #"{"id":9,"method":"get_node","params":{"id":"n1"}}"#),
        (.ancestors(id: "n1"), #"{"id":9,"method":"ancestors","params":{"id":"n1"}}"#),
        (.search(query: "ทะเล beach", offset: 0, limit: 100),
         #"{"id":9,"method":"search","params":{"limit":100,"offset":0,"query":"ทะเล beach"}}"#),
        (.thumbnail(id: "n1"), #"{"id":9,"method":"thumbnail","params":{"id":"n1"}}"#),
        (.readFilePreview(id: "n1", maxBytes: 8_388_608),
         #"{"id":9,"method":"read_file_preview","params":{"id":"n1","max_bytes":8388608}}"#),
        (.exportFile(id: "n1", destPath: "/Users/me/Desktop/a b.jpg"),
         #"{"id":9,"method":"export_file","params":{"dest_path":"/Users/me/Desktop/a b.jpg","id":"n1"}}"#),
        (.setPinned(id: "n1", pinned: true), #"{"id":9,"method":"set_pinned","params":{"id":"n1","pinned":true}}"#),
        (.setPinned(id: "n1", pinned: false), #"{"id":9,"method":"set_pinned","params":{"id":"n1","pinned":false}}"#),
        (.listPins(offset: 0, limit: 200), #"{"id":9,"method":"list_pins","params":{"limit":200,"offset":0}}"#),
        (.pinDownloadStep(maxBytes: 33_554_432),
         #"{"id":9,"method":"pin_download_step","params":{"max_bytes":33554432}}"#),
        (.setSpaceReserve(bytes: 10_737_418_240),
         #"{"id":9,"method":"set_space_reserve","params":{"bytes":10737418240}}"#),
        (.setSpaceReserve(bytes: 0), #"{"id":9,"method":"set_space_reserve","params":{"bytes":0}}"#),
        (.evictCache(bytesToFree: 16_777_216), #"{"id":9,"method":"evict_cache","params":{"bytes_to_free":16777216}}"#),
        (.updateConnection(url: "http://100.64.0.1:8080/ssync", token: "t", deviceName: "Mac"),
         #"{"id":9,"method":"update_connection","params":{"device_name":"Mac","token":"t","url":"http://100.64.0.1:8080/ssync"}}"#),
    ])
    func encodesExactLine(request: DaemonRequest, expected: String) throws {
        #expect(try line(request) == expected + "\n")
        #expect(DaemonRequest.allMethods.contains(request.method))
    }

    @Test func everyNewMethodIsListed() {
        let new = [
            "list_children", "get_node", "ancestors", "search", "thumbnail", "read_file_preview", "export_file",
            "set_pinned", "list_pins", "pin_download_step", "set_space_reserve", "evict_cache", "update_connection",
        ]
        #expect(Array(DaemonRequest.allMethods.dropFirst(18).prefix(13)) == new)
    }

    @Test func descriptionHidesTokensQueriesAndPaths() {
        let reqs: [DaemonRequest] = [
            .updateConnection(url: "https://s", token: "SECRET", deviceName: "d"),
            .search(query: "SECRET", offset: 0, limit: 1),
            .exportFile(id: "x", destPath: "/SECRET"),
        ]
        for r in reqs { #expect(!r.description.contains("SECRET")) }
    }
}

@Suite("NDJSON wave 24 results")
struct Wave24ResultTests {
    @Test func vaultNode() throws {
        let n = try result(nodeJSON, as: VaultNode.self)
        #expect(n.id == "a1" && n.parentID == root && n.name == "IMG_1.HEIC" && n.displayName == "IMG_1.HEIC")
        #expect(n.kind == .file && n.size == 4096 && n.mtimeMs == 1_700_000_000_123 && n.mime == "image/heic")
        #expect(n.width == 4032 && n.height == 3024 && n.durationMs == 0 && n.takenAtMs == 1_699_999_999_000)
        #expect(n.hasThumb && n.pin == .inherited && n.local == .partial)
        #expect(n.isImage && !n.isDirectory && n.isPinned)

        let dir = try result(
            #"{"id":"d","parent_id":"00000000000000000000000000000000","name":"Fotos","display_name":"Fotos","kind":"dir","size":0,"mtime_ms":0,"mime":"","width":0,"height":0,"duration_ms":0,"taken_at_ms":0,"has_thumb":false,"pin":"pinned","local":"full"}"#,
            as: VaultNode.self)
        #expect(dir.isDirectory && dir.pin == .pinned && dir.local == .full && dir.modified == nil)
        #expect(VaultNode.rootID == "00000000000000000000000000000000")
    }

    @Test func vaultNodeRoundTripsWithSnakeCaseKeys() throws {
        let n = try result(nodeJSON, as: VaultNode.self)
        let data = try JSONEncoder().encode(n)
        let obj = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        #expect(Set(obj.keys) == [
            "id", "parent_id", "name", "display_name", "kind", "size", "mtime_ms", "mime", "width", "height",
            "duration_ms", "taken_at_ms", "has_thumb", "pin", "local",
        ])
        #expect(try JSONDecoder().decode(VaultNode.self, from: data) == n)
    }

    @Test func unknownPinOrLocalValueIsTolerated() throws {
        let j = nodeJSON.replacingOccurrences(of: #""pin":"inherited""#, with: #""pin":"future""#)
            .replacingOccurrences(of: #""local":"partial""#, with: #""local":"cloud""#)
        let n = try result(j, as: VaultNode.self)
        #expect(n.pin == .none && n.local == .none)
    }

    @Test func pagesAndLists() throws {
        let page = try result(#"{"items":[\#(nodeJSON)],"total":1234}"#, as: NodePage.self)
        #expect(page.items.count == 1 && page.total == 1234)
        #expect(try result(#"{"items":[]}"#, as: NodeList.self).items.isEmpty)
        #expect(try result(#"{"items":[\#(nodeJSON),\#(nodeJSON)]}"#, as: NodeList.self).items.count == 2)
    }

    @Test func pinInfo() throws {
        let p = try result(
            #"{"items":[{"node":\#(nodeJSON),"file_count":10,"total_bytes":1000,"local_file_count":4,"local_bytes":250}],"total":7}"#,
            as: PinPage.self)
        #expect(p.total == 7)
        let info = try #require(p.items.first)
        #expect(info.node.id == "a1" && info.fileCount == 10 && info.totalBytes == 1000)
        #expect(info.localFileCount == 4 && info.localBytes == 250 && info.fraction == 0.25 && !info.isComplete)
    }

    @Test func smallResults() throws {
        #expect(try result(#"{"data_b64":"AAE="}"#, as: ThumbnailResult.self).data == Data([0, 1]))
        #expect(try result(#"{"data_b64":null}"#, as: ThumbnailResult.self).data == nil)
        #expect(try result(#"{}"#, as: ThumbnailResult.self).dataB64 == nil)
        #expect(
            try result(#"{"data_b64":"aGk=","size":2,"mime":"text/plain","truncated":true}"#, as: FilePreviewResult.self)
                == FilePreviewResult(dataB64: "aGk=", size: 2, mime: "text/plain", truncated: true))
        #expect(try result(#"{"ok":true}"#, as: OkResult.self).ok)
        #expect(
            try result(
                #"{"downloaded_bytes":5,"remaining_bytes":6,"remaining_files":7,"failed_files":1,"done":false}"#,
                as: PinProgress.self)
                == PinProgress(downloadedBytes: 5, remainingBytes: 6, remainingFiles: 7, failedFiles: 1, done: false))
        #expect(
            try result(
                #"{"downloaded_bytes":5,"stored_bytes":3,"remaining_bytes":6,"remaining_files":7,"failed_files":1,"done":false}"#,
                as: PinProgress.self)
                == PinProgress(downloadedBytes: 5, storedBytes: 3, remainingBytes: 6, remainingFiles: 7, failedFiles: 1, done: false))
        #expect(try result(#"{"reserve_bytes":1073741824}"#, as: SpaceReserveResult.self).reserveBytes == 1_073_741_824)
        #expect(try result(#"{"freed_bytes":9}"#, as: EvictCacheResult.self).freedBytes == 9)
        #expect(
            try result(#"{"server_url":"https://n","device_name":"Mac"}"#, as: ConnectionResult.self)
                == ConnectionResult(serverURL: "https://n", deviceName: "Mac"))
    }

    @Test func newDaemonPinProgressDecodesWithLegacySchema() throws {
        struct LegacyPinProgress: Decodable, Equatable {
            let downloadedBytes: UInt64
            let remainingBytes: UInt64
            let remainingFiles: UInt64
            let failedFiles: UInt64
            let done: Bool

            enum CodingKeys: String, CodingKey {
                case downloadedBytes = "downloaded_bytes"
                case remainingBytes = "remaining_bytes"
                case remainingFiles = "remaining_files"
                case failedFiles = "failed_files"
                case done
            }
        }

        let progress = try result(
            #"{"downloaded_bytes":5,"stored_bytes":0,"remaining_bytes":6,"remaining_files":7,"failed_files":1,"done":false}"#,
            as: LegacyPinProgress.self)
        #expect(progress == LegacyPinProgress(downloadedBytes: 5, remainingBytes: 6, remainingFiles: 7, failedFiles: 1, done: false))
    }

    @Test func initVaultUnconfirmed() throws {
        let plain = try result(#"{"recovery_key":"RK","vault_id":"V"}"#, as: InitVaultResult.self)
        #expect(plain.unconfirmed == nil && !plain.isUnconfirmed && plain.servedVaultID == nil && plain.warning == nil)
        let u = try result(
            #"{"recovery_key":"RK","vault_id":"V","unconfirmed":true,"served_vault_id":"W","warning":"check server"}"#,
            as: InitVaultResult.self)
        #expect(u == InitVaultResult(recoveryKey: "RK", vaultID: "V", unconfirmed: true, servedVaultID: "W", warning: "check server"))
        #expect(u.isUnconfirmed)
        let n = try result(#"{"recovery_key":"RK","vault_id":"V","unconfirmed":false,"served_vault_id":null}"#, as: InitVaultResult.self)
        #expect(!n.isUnconfirmed)
    }

    @Test func daemonStatusNewFieldsAreOptional() throws {
        let s = try result(
            #"{"vault_state":"unlocked","mounted":false,"mount_path":null,"server_url":"https://s","device_name":"Mac","head_seq":1,"pending_uploads":0,"syncing":false,"free_bytes":5000000000,"space_reserve_bytes":1073741824,"pin_count":3}"#,
            as: DaemonStatus.self)
        #expect(s.freeBytes == 5_000_000_000 && s.spaceReserveBytes == 1_073_741_824 && s.pinCount == 3)
        let old = try result(MockTransport.status("locked"), as: DaemonStatus.self)
        #expect(old.freeBytes == nil && old.spaceReserveBytes == nil && old.pinCount == nil)
    }

    @Test func mountModeIsOptionalEverywhere() throws {
        let base = #""vault_state":"unlocked","mounted":true,"mount_path":"/m","head_seq":1,"pending_uploads":0,"syncing":false"#
        #expect(try result("{\(base),\"mount_mode\":\"drive\"}", as: DaemonStatus.self).mountMode == .drive)
        #expect(try result("{\(base),\"mount_mode\":\"folder\"}", as: DaemonStatus.self).mountMode == .folder)
        #expect(try result("{\(base)}", as: DaemonStatus.self).mountMode == nil)

        let changed = try NDJSONCodec.decodeEvent(
            name: "mount_changed", data: Data(#"{"mounted":true,"mount_path":"/m","mount_mode":"drive"}"#.utf8))
        #expect(changed == .mountChanged(MountChanged(mounted: true, mountPath: "/m", mountMode: .drive)))
        let oldChanged = try NDJSONCodec.decodeEvent(name: "mount_changed", data: Data(#"{"mounted":false}"#.utf8))
        #expect(oldChanged == .mountChanged(MountChanged(mounted: false, mountPath: nil, mountMode: nil)))

        #expect(try result(#"{"mounted":true,"mount_path":"/m","mount_mode":"folder"}"#, as: MountResult.self).mountMode == .folder)
        #expect(try result(#"{"mounted":true,"mount_path":"/m","mount_mode":"drive"}"#, as: MountResult.self).mountMode == .drive)
        #expect(try result(#"{"mounted":true,"mount_path":"/m"}"#, as: MountResult.self).mountMode == nil)

        let u = try result(#"{"mounted":true,"mount_path":"/m","head_seq":3,"mount_mode":"drive"}"#, as: UnlockResult.self)
        #expect(u == UnlockResult(mounted: true, mountPath: "/m", headSeq: 3, mountMode: .drive))
        #expect(try result(#"{"mounted":false,"mount_path":null,"head_seq":3}"#, as: UnlockResult.self).mountMode == nil)
    }

    @Test func nullOrUnknownMountModeDecodesAsNil() throws {
        #expect(try result(#"{"mounted":true,"mount_path":"/m","mount_mode":null}"#, as: MountResult.self).mountMode == nil)
        #expect(try result(#"{"mounted":true,"mount_path":"/m","mount_mode":"hologram"}"#, as: MountResult.self).mountMode == nil)
        #expect(try result(#"{"mounted":true,"mount_path":"/m","head_seq":1,"mount_mode":7}"#, as: UnlockResult.self).mountMode == nil)
    }

    @Test func mountModeLabels() {
        #expect(MountMode.allCases == [.folder, .drive])
        #expect(MountMode.folder.rawValue == "folder" && MountMode.drive.rawValue == "drive")
        #expect(MountMode.folder.label == "Folder" && MountMode.drive.label == "Network Drive")
        #expect(MountMode.folder.description.contains("~/sSync"))
        #expect(MountMode.drive.description.contains("Locations"))
    }
}

@Suite("Server address")
struct ServerAddressTests {
    @Test(arguments: [
        ("Http://100.64.0.1:8080", "http://100.64.0.1:8080"),
        ("HTTPS://S.example/Path", "https://S.example/Path"),
        ("  https://s.example \n", "https://s.example"),
        ("hTtP://x", "http://x"),
        ("s.example", "s.example"),
        ("", ""),
    ])
    func normalizes(raw: String, expected: String) {
        #expect(ServerAddress.normalize(raw) == expected)
    }

    @Test func insecureDetection() {
        #expect(ServerAddress.isInsecure("Http://x"))
        #expect(ServerAddress.isInsecure(" http://x"))
        #expect(!ServerAddress.isInsecure("https://x"))
        #expect(!ServerAddress.isInsecure("httpx://x"))
        #expect(VaultViewModel.isInsecure(url: "HTTP://100.64.0.1"))
    }

    @Test func validity() {
        #expect(ServerAddress.isValid("Https://s.example"))
        #expect(ServerAddress.isValid("http://100.64.0.1:8080/ssync"))
        #expect(!ServerAddress.isValid("https://"))
        #expect(!ServerAddress.isValid("http://"))
        #expect(!ServerAddress.isValid("ftp://x"))
        #expect(!ServerAddress.isValid("s.example"))
    }

    @Test func admissionIdentityMatchesCoreRouteAliasesAndPreservesBoundaries() {
        let canonical = ServerAddress.admissionScope("https://S.example")
        #expect(canonical == "https://s.example:443/v1")
        for alias in ["https://s.example/", "https://s.example/v1", "https://S.example:443/v1/"] {
            #expect(ServerAddress.admissionScope(alias) == canonical, "alias: \(alias)")
        }
        #expect(ServerAddress.admissionScope("http://s.example") == "http://s.example:80/v1")
        #expect(ServerAddress.admissionScope("http://127.000.000.001") == "http://127.0.0.1:80/v1")
        #expect(ServerAddress.admissionScope("https://[0:0:0:0:0:0:0:1]") == "https://[::1]:443/v1")
        #expect(ServerAddress.admissionScope("https://s.example/deploy") != canonical)
        #expect(ServerAddress.admissionScope("https://s.example:444") != canonical)
        #expect(ServerAddress.admissionScope("https://s.example/v1?x=1") == nil)
    }
}

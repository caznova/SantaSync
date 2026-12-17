import Foundation
import Testing

@testable import SsyncMacCore

@Suite struct DurableCodecTests {
    @Test(arguments: [
        (DaemonRequest.transferEnqueue(localPath: "/tmp/source", parentID: "p", name: "report", mime: nil, conflictPolicy: .keepBoth),
         #"{"id":7,"method":"transfer_enqueue","params":{"conflict_policy":"keep_both","local_path":"/tmp/source","name":"report","parent_id":"p"}}"#),
        (.transferEnqueue(localPath: "/tmp/source", parentID: "p", name: "report", mime: "text/plain", conflictPolicy: .overwrite),
         #"{"id":7,"method":"transfer_enqueue","params":{"conflict_policy":"overwrite","local_path":"/tmp/source","mime":"text/plain","name":"report","parent_id":"p"}}"#),
        (.transferList(offset: 2, limit: 4), #"{"id":7,"method":"transfer_list","params":{"limit":4,"offset":2}}"#),
        (.transferRunQueue(maxJobs: 4), #"{"id":7,"method":"transfer_run_queue","params":{"max_jobs":4}}"#),
        (.transferCancel(jobID: UInt64.max), #"{"id":7,"method":"transfer_cancel","params":{"job_id":18446744073709551615}}"#),
        (.transferResume(jobID: UInt64.max), #"{"id":7,"method":"transfer_resume","params":{"job_id":18446744073709551615}}"#),
        (.transferRemove(jobID: UInt64.max), #"{"id":7,"method":"transfer_remove","params":{"job_id":18446744073709551615}}"#),
        (.setActiveFolder(folderID: "p"), #"{"id":7,"method":"set_active_folder","params":{"folder_id":"p"}}"#),
        (.setActiveFolder(folderID: nil), #"{"id":7,"method":"set_active_folder","params":{}}"#),
        (.activeFolder, #"{"id":7,"method":"active_folder","params":{}}"#),
        (.setTransferPolicy(paused: false, wifiLanOnly: true, windows: [.init(startMinute: 0, endMinute: 1440)]),
         #"{"id":7,"method":"set_transfer_policy","params":{"paused":false,"wifi_lan_only":true,"windows":[{"end_minute":1440,"start_minute":0}]}}"#),
        (.setNetworkClass(.cellular), #"{"id":7,"method":"set_network_class","params":{"network":"cellular"}}"#),
        (.transferPolicyBlock, #"{"id":7,"method":"transfer_policy_block","params":{}}"#),
    ])
    func encodes(request: DaemonRequest, expected: String) throws {
        #expect(String(decoding: try NDJSONCodec.encodeRequest(id: 7, request), as: UTF8.self) == expected + "\n")
    }

    @Test func networkClassificationTreatsExpensiveWifiAsMetered() {
        #expect(NetworkClass.classify(satisfied: false, wired: true, wifi: true, cellular: false, expensive: false) == .offline)
        #expect(NetworkClass.classify(satisfied: true, wired: true, wifi: false, cellular: false, expensive: true) == .lan)
        #expect(NetworkClass.classify(satisfied: true, wired: false, wifi: true, cellular: false, expensive: false) == .wifi)
        #expect(NetworkClass.classify(satisfied: true, wired: false, wifi: true, cellular: false, expensive: true) == .cellular)
        #expect(NetworkClass.classify(satisfied: true, wired: false, wifi: false, cellular: true, expensive: false) == .cellular)
        #expect(NetworkClass.classify(satisfied: true, wired: false, wifi: false, cellular: false, expensive: false) == .unknown)
    }

    @Test func decodesQueueSnapshotAndGroupProgress() throws {
        let snapshot = #"{"event":"durable_transfers_changed","data":{"jobs":[{"id":18446744073709551615,"state":"cancelled","parent_id":"p","name":"report","size":16,"bytes_done":8,"node_id":"f","error":null}]}}"#
        guard case .event(.durableTransfersChanged(let list)) = try NDJSONCodec.decodeLine(Data(snapshot.utf8)) else {
            Issue.record("expected queue snapshot")
            return
        }
        #expect(list.jobs.first?.id == UInt64.max)
        #expect(list.jobs.first?.state == .cancelled)
        #expect(list.jobs.first?.bytesDone == 8)
        let update = #"{"event":"durable_transfer_progress","data":{"bytes_done":8,"bytes_total":16}}"#
        guard case .event(.durableTransferProgress(let progress)) = try NDJSONCodec.decodeLine(Data(update.utf8)) else {
            Issue.record("expected group progress")
            return
        }
        #expect(progress.bytesDone == 8)
        #expect(progress.bytesTotal == 16)
        let focus = try NDJSONCodec.decodeResult(ActiveFolderResult.self, from: Data(#"{"folder_id":null}"#.utf8))
        #expect(focus.folderID == nil)
    }
}

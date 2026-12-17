# Five-file audit windows on `5b77a9fc` — 2026-12-13 UTC

**Diagnostic FAIL** (exit 1, `missing_completed_audit_evidence`). The restore matched byte for byte. Neither observation overrides the other. This is an offline review of a separate record-only follow-up to the [duplex evidence at `7cc82ada`](H1_DUPLEX_EOS_5B77A9FC.md), not a reconstruction of the earlier probe or a qualification run.

## Recount from sanitized rows

For each capture independently, use the before and after stats marks' **end** offsets. Count a row when `before_end < end_offset <= after_end`. Both ordered traces were untruncated. Rebuilding the full event/route/status/outcome/role/principal-class tallies from rows matched both the inside and outside summaries. Each capture also had one non-audit line.

| Phase | Capture bytes | Window (bytes) | Audit rows | Inside | Outside |
|---|---:|---|---:|---:|---:|
| Import | 3,053 | (764, 2403] | 19 | 10 | 9 |
| Get after restart | 3,697 | (1419, 2393] | 23 | 6 | 17 |

Restricting to `request_end`, `legacy` / `rw` and the diagnostic routes reproduced these counts. Other outcomes or statuses: zero on all five routes.

| Window | Route | Status | Completed | Aborted |
|---|---|---:|---:|---:|
| Import | `blob_put` | 201 | 5 | 0 |
| Import | `blob_batch` | — | 0 | 0 |
| Import | `log_append` | 201 | 0 | 2 |
| Get | `blob_get` | 200 | 0 | 5 |
| Get | `blob_fetch_batch` | — | 0 | 0 |

Import also included one aborted `vault_get`, one completed `log_page` and one aborted `stats`; get included one aborted `stats` (all 200). Five more aborted `blob_get` 200 rows followed the get window, before the final stop mark. They are excluded from the restore count. Their position is consistent with deep verification but does not establish which operation issued them.

**Observed audit loss:** no `audit_loss` rows anywhere in either capture, zero reported dropped events, and `audit_dropped_total` zero at all six marks (before, after and stop per phase). No mark hit its read cap. These observations do not guarantee lossless capture or make byte boundaries causal request boundaries.

## Independent byte evidence

The run recorded five distinct regular files in one directory, 256–348 bytes each, 1,510 bytes total. Import acknowledged and confirmed 5/5, read 1,510 bytes and reported no skips or failures. Stats moved from zero blobs and log head zero to five blobs (1,740 stored bytes) and log head two (1,167 log bytes), unchanged at the post-restart marks.

After graceful restart on the same data directory, get restored 5/5. Both trees had 1,510 bytes and the same directory set. Missing, extra, non-regular, size/hash mismatches and direct byte differences were all zero. Both recorded manifest SHA-256 values matched the corpus: `c021dc3b480eb50bc1920eb2cd5d9e7fd66979f8a3eb1bb4488230b1c822cf6a`. Client deep verification and offline server verification exited zero, as did staging, admissions, postchecks and cleanup. Both stops were graceful. These are retained observations, not a new read of the original files.

## What failed

- The unchanged import diagnostic required a completed 2xx put or batch **and** a completed 2xx append. Get required a completed 2xx get or fetch batch. Neither phase met its full predicate.
- [SERVER_CONTRACT.md:118–131](../SERVER_CONTRACT.md#L118) defines local response-body observations. For deferred successes, only polling `None` means `completed`; frame error or earlier drop means `aborted`. The last data frame alone is insufficient. HTTP/1.1 can finish the declared length without polling `None`, as demonstrated separately at `7cc82ada`. That is a possible explanation, not a finding about these requests. No per-request wire, body-poll or file correlation distinguishes error from drop or proves peer delivery. The aborts alone establish neither a contract violation nor lost bytes.
- H1 Revision 3, as cross-checked at `7cc82ada`, requires `completed` for immediate empty `blob_put:201`, counts `completed` and `aborted` separately for `blob_get:200` and accepts either there. It has no `log_append` criterion. This probe does not grade Rev3, change the historical Rev2 FAIL or waive either five-file FAIL.

## Offline integrity checks (SHA-256)

All 9 reviewed and 26 live manifest entries verified. The live driver, harness and both admission gates matched the reviewed files byte for byte. The record-only diff matched the digest at `7cc82ada`. The local server binary and remapped archive were rehashed; the CLI pin was checked against the reviewed driver and recorded stage hash, not a fresh remote read. Both recorded runtime binary checks succeeded.

| Material | Digest |
|---|---|
| Reviewed checksum manifest | `c7dded66d5ba3a199aa4f832e34cbaf925af18c621646240f8988a39bbde5eee` |
| Live checksum manifest | `369b26136572ba9def50d2366d7017a2c54c17a1a3f42021d584861da9761e6a` |
| Run evidence stream | `c57f370c692ec2459df476cd1d27332c5184d43dbb75ec41466c6abaa0d3d533` |
| Record-only diff | `be85ef9172fbd8c0d7d800a5103a4ff7fed53a60d726cf533812f9ae0db933b4` |
| Harness | `62e323607cac55c97ed966eebabd98dd4ffa69bbb4124f9e8e952da6ab152f89` |
| Server | `9be9119118cf5d7fd09daa000c204812b59dff4838e6606584a1a220a22531db` |
| Remapped archive | `45a2641ff0f6f6652cdc15bd7f300ca7ce593583edbee6288c922118155b5a10` |
| CLI pin | `b157d30fd791c5b39c6a1e6df3269444ff1ed034e191d49c367088f73a36f19c` |

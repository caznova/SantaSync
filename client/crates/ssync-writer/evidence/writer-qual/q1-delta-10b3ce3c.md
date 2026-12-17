# Q1 Core overwrite — 2026-12-13

Base `10b3ce3c8a5ba2c01bb7f02e6cd81bab39fc3efe` plus the test-only enhancement here. macOS, Cargo 1.94.1. Private mktemp HOME/TMPDIR/CARGO_HOME and target, cloned registry, empty inherited environment except explicit paths. sandbox-exec denied network* (same-profile 127.0.0.1:1 connect_ex returned EPERM) and writes outside scratch except /dev/null. xcrun cache write denied; build succeeded. No listener or server.

```
cargo test --offline --locked --release -q -p ssync-core --test vault -- --ignored --exact adaptive_writer::one_percent_edit_measured_upload_bodies_under_two_percent --nocapture
source_bytes=838860800 changed_bytes=8388608 PUT_bodies=8388654 log_bodies=3593 reused_chunks=99/100 ratio=1.000434% (MemoryRemote actual bodies, not HTTP/TLS framing)
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 306 filtered out; finished in 13.09s
```

Core upload_stream, delta on, compression off; deterministic BLAKE3 stream replaced over the first aligned 8 MiB of 800 MiB. Overwrite only: 8,392,247 encrypted payload bytes. MemoryRemote stats sum retained values, not traffic counters: one new blob PUT and one positive log append, no batch PUT or checkpoint PUT, so growth measures accepted bodies here, not retries in general. Same node, first ID changed, 99 reused. Fresh reader with separate database/cache synced committed records and compared length and every restored byte against the edited generator.

Partial only: docs/PHASE3_PLAN.md:89 requires <2% wire at scale. No request metadata, framing or transport measured; ordinary/queued writer_wire tests require a server and were not run. No queued or scattered-edit result. Core README:32's v1-only statement is stale for this path. Writer CLI directory import is separate (EVIDENCE.md:57 reports full resend). No repeat of the 10 GiB resume workload.

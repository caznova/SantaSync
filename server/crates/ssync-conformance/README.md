# ssync-conformance

An independent blocking HTTP/1.1 client for the sSync v1 wire contract. It does not start a server, access the server's filesystem, or use the server crate.

```sh
cargo run -p ssync-conformance -- --url http://127.0.0.1:8787 --token "$TOKEN" --fresh
cargo run -p ssync-conformance -- --url http://127.0.0.1:8787 --token "$TOKEN"
```

Use a **dedicated test vault without other writers**. The first command additionally checks empty stats, absent vault and a log starting at seq 1. The second works on an empty or previously exercised server. Without `--fresh`, reads, stats deltas and writes use the observed head/state, not a hard-coded cursor. Existing vault headers on a conforming server retain their original bytes.

Except when the freshness preflight refuses to proceed, each run writes persistent test data (roughly 50 MiB of payload, plus storage overhead). In particular, checking the default log page size uses 257 small appends, and the default byte budget uses four 8 MiB records. There is no cleanup/delete API. The default and maximum long-poll timeouts are measured concurrently; allow at least a minute. Supply a plain HTTP origin reachable by both the HTTP client and the partial-upload socket.

Checks print individual `PASS` or `FAIL` lines followed by totals. If `--fresh` cannot establish emptiness, it exits before its first write (even an unauthorized write probe). Otherwise a failed check does not stop later checks; the process exits 1 if any failed. Exit 2 indicates invalid arguments. Server faults and storage exhaustion are not injected: if encountered, their response envelopes are checked and the affected operation fails. Disk durability, old vault versions, constant-time comparison and device-label persistence are not provable by HTTP alone.

Helper tests: `cargo test -p ssync-conformance`.

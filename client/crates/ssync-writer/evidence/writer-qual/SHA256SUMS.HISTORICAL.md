# SHA256SUMS is a historical manifest

`SHA256SUMS` is unchanged. It verifies the historical writer-qual logs, `EVIDENCE.md`,
and test sources as of client `6d810a6d` (merge of `75e0e601` + `6691d1e7`), where
`tests/cases/recovery.rs` = `65658a5a...`. The qualifying logs in this directory were
produced against that commit and have not been regenerated or relabelled.

Subsequent commits changed `tests/cases/recovery.rs`:

- `30677bcd` (`clippy::type_complexity`, local type alias): `433c26e0...`
  (recorded in `52d26f00`).
- `c8720b59` and `4b1399f3` (batched writer resume tests): `d0bd0faf...`
  (current at `f15307c7`).

Because `SHA256SUMS` is preserved as the historical `6d810a6d` manifest,
`shasum -a 256 -c SHA256SUMS` is expected to fail on `../../tests/cases/recovery.rs`
alone at `30677bcd` and every descendant, while all 8 historical `.log` files,
`EVIDENCE.md`, `../../tests/cases/encoding.rs`, and `../../tests/writer.rs` still match.

`SHA256SUMS.current-source` records **current-source integrity only** for the three
tracked test source files (`recovery.rs`, `encoding.rs`, `writer.rs`). It intentionally
excludes historical logs, `EVIDENCE.md`, and any self-referential manifest entries, and
verifying it does **not** substitute for re-running the historical qualifying suites.

Verify from this directory:

    shasum -a 256 -c SHA256SUMS.current-source
    git show 6d810a6d:crates/ssync-writer/tests/cases/recovery.rs | shasum -a 256   # 65658a5a...

Or run the offline named manifest checks (including tamper, stale-digest, log-mixing,
and self-referential refusal):

    cargo test --locked --offline -p ssync-writer --test manifest

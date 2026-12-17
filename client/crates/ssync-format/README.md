# ssync-format

The sSync v1 vault format (`docs/FORMAT.md`) as a pure library: no I/O, network or database.
All ids and hashes are binary (`Id = [u8; 16]`, `Hash = [u8; 32]`); hex is the caller's concern.
Every fallible call returns `ssync_format::Result<T>` with `ssync_format::Error`.

## Errors

| `Error` | meaning | CLIENT_API mapping |
|---|---|---|
| `WrongPassword` / `WrongRecoveryKey` | unwrap failed (never reported as corruption) | `WrongPassword` |
| `InvalidHeader` | malformed JSON, unknown `format`/`version`/`alg`, KDF params out of range (checked before Argon2) | `Corrupt` / `Protocol` |
| `InvalidRecoveryText` | recovery key text does not parse | `InvalidArgument` |
| `Authentication` | AEAD tag or header check failed, or unexpected vault id on refresh | `Corrupt` |
| `Invalid(&str)` | wrong version byte, truncated or wrong-length input, bad argument | `Corrupt` (on read) |
| `FileTooLarge` | writer file entry exceeds 500 GiB or 128,000 chunks | report the file as too large |
| `InvalidOp(index::InvalidOp)` | local op would be skipped by every reducer (e.g. `FileKeyLength`) | refuse the batch |
| `HashMismatch` | blob bytes do not hash to the id, or content hash mismatch | `Corrupt` |
| `Decode` | authenticated record plaintext is not a `LogRecord` | `Corrupt` (skip the record) |
| `Kdf`, `Random` | Argon2 could not allocate / OS RNG failed | `Io` |

`Error::is_corruption()` is true for `Invalid`, `Authentication`, `HashMismatch`, `Decode`.
No function ever returns plaintext whose authentication failed.

## Keys (`keys.rs`)

`MasterKey`, `FileKey`, `RecoveryKey`, `LogKey`, `LocalKey`: 32-byte secrets, zeroized on drop, `Debug` redacted,
not `Clone`. Each has `from_bytes(&[u8; 32])` and `as_bytes() -> &[u8; 32]` (copies you make are yours
to erase).

```rust
FileKey::generate() -> Result<FileKey>          // one per encrypted file version
MasterKey::log_key(&self) -> LogKey             // blake3::derive_key("sSync v1 log record key", MK)
MasterKey::local_key(&self) -> LocalKey         // K_local = blake3::derive_key("sSync v1 local store key", MK)
RecoveryKey::to_text(&self) -> Zeroizing<String> // "ABCD-EFGH-…" 13 groups of 4, base32 upper case
RecoveryKey::parse(&str) -> Result<RecoveryKey>  // ignores case, '-', ASCII space, tab, CR and LF
random_id() -> Result<Id>                        // 16 random non-zero bytes (node, device, record ids)
```

A pasted recovery key may span lines. Other characters outside the base32 alphabet, including
other controls and Unicode spaces, are invalid.

The session key in CLIENT_API (`export_session_key`) is the master key: `mk.as_bytes()` /
`MasterKey::from_bytes`.

## Vault header (`VaultHeader`)

```rust
VaultHeader::create(password: &str) -> Result<(VaultHeader, MasterKey, RecoveryKey)>
    // writer params m_kib=65536 t=3 p=1; show recovery.to_text() once
VaultHeader::from_json(bytes: &[u8]) -> Result<VaultHeader>   // <=4096 UTF-8 bytes, closed schema, no KDF
VaultHeader::to_json(&self) -> Result<Vec<u8>>                // canonical bytes for storage / PUT
VaultHeader::vault_id(&self) -> &Id
VaultHeader::verify_with_master_key(&self, master: &MasterKey, expected_vault_id: &Id) -> Result<()>
    // use on header refresh before replacing the trusted header
VaultHeader::open_with_password(&self, password: &str) -> Result<MasterKey>     // NFC-normalizes
VaultHeader::open_with_recovery_key(&self, &RecoveryKey) -> Result<MasterKey>
VaultHeader::change_password(&self, old: &str, new: &str) -> Result<VaultHeader>
VaultHeader::reset_password(&self, &RecoveryKey, new: &str) -> Result<VaultHeader>
    // both: fresh salt + nonce, recovery wrap unchanged; PUT the result with If-Match
```

Argon2id at the writer parameters (64 MiB) took about 20 s per run in a debug test build on the
development machine. I did not time a release build. Run it off the UI thread.

## Blobs (`blob.rs`)

```rust
seal_chunk(&FileKey, index: u64, file_size: u64, chunk_size: u32, plain: &[u8]) -> Result<Vec<u8>>
    // plain.len() must equal chunk_len(file_size, chunk_size, index)
open_chunk(&FileKey, index, file_size, chunk_size, blob: &[u8]) -> Result<Vec<u8>>
    // authenticates with AAD(index, file_size) and checks the plaintext length
seal_thumb(&FileKey, jpeg: &[u8]) -> Result<Vec<u8>>      // 1..=1 MiB
open_thumb(&FileKey, blob: &[u8]) -> Result<Vec<u8>>
blob_id(stored: &[u8]) -> Hash                             // BLAKE3 of stored bytes
verify_blob_id(stored: &[u8], expected: &Hash) -> Result<()>   // call before open_*
content_hash(plain: &[u8]) -> Hash                          // or stream with blake3::Hasher
verify_content_hash(actual: &Hash, expected: &Hash) -> Result<()>
check_chunk_size(u32) -> Result<()>                         // v1 bound: 65536..=8388608
blob::writer_chunk_count(size, chunk_size) -> Result<u64>   // preflight before staging/upload; FileTooLarge on excess
chunk_count(size, chunk_size) -> Result<u64>                // ceil(size / chunk_size)
chunk_len(size, chunk_size, index) -> Result<usize>         // expected plaintext length
chunk_byte_range(size, chunk_size, index) -> Result<Range<u64>>
chunks_for_range(size, chunk_size, offset, len) -> Result<Range<u64>>
    // chunk indexes covering [offset, offset+len), clamped to size; empty range = nothing to read
```

The unversioned helpers above are the **v1-strict** API: they accept only the v1 chunk-size range
(`65536..=8388608`, `MAX_CHUNK_SIZE == MAX_CHUNK_SIZE_V1`), exactly as before Phase 3. For an entry
of any version use the `blob::*_for_version(…, format_version)` forms
(`check_chunk_size_for_version`, `chunk_count_for_version`, `chunk_len_for_version`,
`chunk_byte_range_for_version`, `chunks_for_range_for_version`); version 2 accepts up to
`MAX_CHUNK_SIZE_V2` (16 MiB) and versions above 2 are refused.

### Format v2 chunks (FORMAT.md §4.1, §5.4)

```rust
blob::open_file_chunk(&FileInfo, vault_id: &Id, index, blob: &[u8]) -> Result<Vec<u8>>
    // verify_blob_id against chunk_id(index), select the slot key, dispatch on format_version
blob::open_chunk_for_version(&FileKey, vault_id, format_version, index, size, chunk_size, blob)
blob::seal_chunk_v2(&FileKey, vault_id, chunk_size, plain, try_compress) -> Result<Vec<u8>>
blob::max_chunk_blob_len_for_version(size, chunk_size, index, format_version) -> Result<u64>
    // space to reserve for a stored chunk: 41 + len (v1), at most 46 + len (v2)
FileInfo::key_for_chunk(index) -> Option<FileKey>   // slot 0 = file_key, k > 0 = key_slots[k-1]
```

Phase 3 readers must decode both chunk versions: read file entries through `open_file_chunk` (or
`open_chunk_for_version` with `key_for_chunk`), not `open_chunk` with `file_key()`, which is v1-only.
Size space reservations with `max_chunk_blob_len_for_version`, not `ENVELOPE_OVERHEAD`.

### Same-file delta overwrite (`delta.rs`, FORMAT.md §5.4)

```rust
delta::plan_delta(delta_enabled, DeltaTarget, Option<DeltaBase>, (FingerprintKey, &[Hash]))
    -> Result<DeltaPlan, RekeyReason>             // plan.reuse() gives read-only upload decisions
delta::build_delta_entry(DeltaBase, DeltaTarget, &plan, &[Option<Hash>], &fresh_key)
    -> Result<FileInfo>                            // appends fresh_key to key_slots
delta::chunk_fingerprint(plain) -> Hash            // BLAKE3; cache only in store.db under K_local
```

`plan_delta` returns a `RekeyReason` for every mandatory full re-key: delta disabled, no base or a
different node, a base that is not a valid v2 entry, a file under 8 MiB (`MIN_DELTA_FILE_SIZE`), 16
slots already in the base, fingerprints not cached under the base's `(node_id, node_seq)`, or more
than half the chunks changed. A chunk is reused only at the same index and only if its length
matches the new entry. On a re-key, re-encrypt everything under a fresh `file_key` and clear both
slot fields. `FileInfo::should_rekey_compact` covers only the two count-based triggers. `build_delta_entry` accepts
only a planner-issued plan for the same base `(node_id, node_seq)` and manifest, and the same
target node, layout, content hash and chunk fingerprints. Uploaders remain responsible for using
the planned plaintext, a fresh key and fresh nonces for changed chunks.

**Integration owner:** v2 read/write dispatch and delta persistence belong in the shared Rust
integration layer: `ssync-core` owns SQLCipher `store.db` access, `K_local`-protected
`(node_id, node_seq)` fingerprint caching and reader dispatch; `ssync-writer` owns staging,
version-aware upload sizing, v2 sealing, delta planning and record construction. These crates must
integrate and test the format APIs before any writer emits v2 entries. macOS/iOS/Android platform
layers remain consumers of the shared Rust APIs and are not format integration owners.

The thumbnail wire functions authenticate the bytes and enforce a plaintext length of 1 byte to
1 MiB, inclusive. The producer supplies a baseline JPEG at most 512 pixels on its longer side,
with orientation applied and metadata removed; the wire functions do not inspect JPEG structure.

Constants: `blob::{WRITER_CHUNK_SIZE, MIN_CHUNK_SIZE, MAX_CHUNK_SIZE, MAX_CHUNK_SIZE_V1, MAX_CHUNK_SIZE_V2,
MAX_THUMB_BYTES, ENVELOPE_OVERHEAD, CHUNK_V2_OVERHEAD}` (v1 overhead = 1 version byte + 24 nonce + 16 tag = 41;
v2 = 1 version + 1 flags + 4 plain_len + 24 nonce + 16 tag = 46).

Reading a range: `chunks_for_range`, then for each index `verify_blob_id(bytes, &file.chunk_id(i)?)`
and `open_chunk`, and slice using `chunk_byte_range`. When a whole file is read, also check
`content_hash`.

## Log records (`record.rs`)

Prost messages written by hand, field for field as in FORMAT.md §5: `LogRecord`, `Op`
(`op::Kind::{Put, Remove}`), `PutNode`, `RemoveNode`, `NodeKind` (`Unspecified/Dir/File`; the field
`PutNode.kind` is a raw `i32`, so use `NodeKind::Dir as i32` and `NodeKind::try_from(i32)`),
`FileInfo`, `Thumb`, `Media`. `prost::Message` gives `encode_to_vec` and `decode`.

```rust
seal_record(&LogKey, vault_id: &Id, record_id: &Id, &LogRecord) -> Result<Vec<u8>>
    // checks device_id, <=1000 ops, record-local op validity, writer file limits and encoded length <=4 MiB before allocating plaintext
open_record(&LogKey, vault_id: &Id, record_id: &Id, bytes: &[u8]) -> Result<LogRecord>
Op::put(PutNode) -> Op;  Op::remove(id: Id, base_seq: u64) -> Op
FileInfo::chunk_id(index) -> Option<Hash>;  FileInfo::chunk_id_count() -> usize
FileInfo::file_key() -> Option<FileKey>    // None unless exactly 32 bytes
```

`FileInfo` redacts `file_key` in `Debug` and zeroizes it on drop. If you use prost directly,
you own the plaintext input/output buffers: erase them too. For example, encode into a
`Zeroizing<Vec<u8>>` preallocated to `encoded_len()`; growing a buffer of plaintext can free an
unwiped allocation. Copies made by taking, replacing or cloning the public `file_key` Vec are
also the caller's responsibility. Use `open_record` for incoming log
entries: it authenticates, counts the top-level ops without materializing them, then decodes from
zeroizing storage. The reader accepts frames through 8 MiB, not just the writer's 4 MiB of plaintext. Over 1,000 ops or a non-16-byte `device_id` is `Decode`: skip the **whole**
record and report it. A malformed thumbnail id, by contrast, invalidates just its `PutNode`.
Before sealing, the writer uses the reducer's own op checks. One invalid put, remove,
or absent op kind refuses the whole record. `Error::InvalidOp` identifies the reducer reason;
invalid names, chunk sizes and in-limit lists of the wrong length retain their `Error::Invalid`
errors. Callers normalize names and handle collisions before sealing. Over-limit files or lists
are `FileTooLarge`. Readers impose neither writer cap.

Sealing checks the batch, not just its individual fields: an ID keeps its kind through removal;
all writes stamp the same, positive append seq; a remove needs a matching version; content
conflicts need distinct slots in the reader's 17-candidate chain. This does **not** require a
particular server head or an empty index. An otherwise valid single put can still meet a different
kind on the reader, and an otherwise valid remove can still be stale. A parent repaired to root
is not a dropped op.

Distinct new puts need only the field checks and a table of written IDs. For interacting ops the
preflight checks for a consistent sequence of writes, including writes to implicit conflict copies.
It never assumes an arbitrary ID is a possible copy of a file from an unknown earlier seq.
A copy can occupy a slot needed to steer a later conflict even if no op names that slot. Only
occupants required in the starting index count against earlier records' capacity. The search tries
versions visible in the record first. If it exhausts its budget (one million work units per batch)
it refuses with `Invalid("record: index history search limit reached")`, not a definitive op error. A contrived but feasible
batch requiring a particular hidden history can therefore be refused. This check is local writer
policy, never peer record admission.

## Names (`name.rs`)

```rust
is_valid_name(&str) -> bool             // 1..=255 bytes, NFC, not "."/"..", no '/' or NUL
normalize_name(&str) -> Result<String>  // NFC, then validate (writers)
conflict_name(name, old_seq) -> String  // "a (conflict 7).jpg"
display_name(name, rank) -> String      // rank 0: name, 1: "name (2)", 2: "name (3)"
```

## Index reducer (`index.rs`)

```rust
pub trait NodeStore {
    type Error;
    fn get(&self, id: &Id) -> Result<Option<Node>, Self::Error>;
    fn put(&mut self, node: Node) -> Result<(), Self::Error>;   // insert or replace by node.id
}
pub struct Node { id, parent_id, name, kind: NodeKind, mtime_ms, file: Option<FileInfo>,
                  seq, created_seq, removed: bool }

apply_record(&mut S, seq: u64, &LogRecord) -> Result<Vec<OpOutcome>, ApplyError<S::Error>>
apply_op(&mut S, seq: u64, &Op) -> Result<OpOutcome, ApplyError<S::Error>>
is_visible(&S, &Id) -> Result<bool, ApplyError<S::Error>>   // walks ancestors; root = true
display_names(&[Node]) -> Vec<String>     // for one folder's visible children, in input order
display_name_among(&Node, same_name_siblings: &[Node]) -> String
conflict_id(&Id, seq) -> Id
validate_put(&PutNode) -> Result<(Id, Id, NodeKind), InvalidOp>
check_device_counter(last_seen: Option<u64>, counter: u64) -> CounterCheck   // §5.3, warning only
MemoryStore                               // reference HashMap implementation
ROOT_ID: Id = [0; 16]
```

- The root is implicit: the reducer never calls `get(ROOT_ID)` or `put` with it. Do not store it.
- `apply_record` skips a record with a bad device id or too many ops without visiting the store or
  returning any op outcomes. On the wire path `open_record` already reports these errors as `Decode`.
- Within one `apply_record`, creates reuse directories already verified to reach the root; a parent-first
  chain needs only a linear number of lookups. A run of file creates under valid existing folders
  reads each new file ID once and each distinct ancestor at most once (shared paths included).
  Updates always walk the proposed path, and a folder move
  clears the cache. `apply_op` in isolation has no cached paths. No scans. Run each record
  inside one database transaction; the reducer itself is not transactional. If a `get`/`put` fails
  the error comes back as `ApplyError::Store`; roll back the record and retry later.
- `ApplyError::CorruptCycle` means the store already held a parent cycle, which the reducer never
  creates.
- `OpOutcome`: `Created`, `Replaced`, `Conflict { id, copy_id }`, `Removed`, `RemoveIgnored`,
  `Invalid(InvalidOp)`. `changed_ids()` lists the nodes written (for cache invalidation).
- Visibility and display names are computed from the store; ssync-core can do them in SQL (a
  recursive ancestor check, and `ROW_NUMBER() OVER (PARTITION BY parent_id, name ORDER BY created_seq, id)`
  for the suffix rank). `display_names` defines the expected result.

## Reducer details

- Conflict copy id already taken: try the first candidate plus 16 re-derivations from the taken id
  (17 candidates total). If all are taken, the op is `Invalid(ConflictIdTaken)`.
- When extension + conflict marker exceed 255 bytes: drop the stem and truncate the extension from its end.
- Display suffix tie-break when `created_seq` is equal: ascending raw id. The suffix goes after the
  whole name (`a.jpg (2)`).
- A display name can equal a literal stored name (e.g. `a.jpg (2)`). Only node ids identify nodes.
- A later put that explicitly addresses a conflict copy id is an ordinary write.
- Conflict copy of a removed node keeps `removed = true`; the incoming version clears it on the node.
- `RemoveNode` with a malformed or root id is `Invalid`.

## Tests

`python3 crates/ssync-format/check-zeroize.py` checks that every locked runtime dependency that offers a
`zeroize` feature resolves with it enabled on the host, aarch64-linux-android and x86_64-linux-android.
It checks each target separately, independently of the other workspace crates. Run
`python3 crates/ssync-format/tests/zeroize_targets.py` to exercise the negative case.

`cargo test -p ssync-format` runs the independent wire and multi-lane password vectors in
`tests/oracle/answers.json`. `tests/oracle/generate.mjs` reproduces them with the PHC Argon2
reference CLI, Noble's JavaScript BLAKE3 and XChaCha20-Poly1305, and Scure's RFC 4648 base32.
The CLI and JS packages are needed only to regenerate, never to run the tests or build the crate.

The original round-trip and known-answer vectors are in `tests/vectors.json`. They are produced
with fixed keys and nonces through `#[cfg(test)]` seams that the public API cannot reach, and
checked by `src/vectors.rs`. Regenerate them only for an intentional format change:
`SSYNC_REGEN_VECTORS=1 cargo test -p ssync-format vectors_match`.

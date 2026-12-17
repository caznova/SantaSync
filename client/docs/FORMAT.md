# sSync vault format, version 1 with Phase 3 version 2 extensions

Format v2 extends the chunk blob and `FileInfo` encodings; the vault header and log envelope remain v1.

Everything in this document happens on the client. The server stores the results as opaque bytes (see
`PROTOCOL.md`) and never sees a key. MUST / SHOULD / MAY are used as in RFC 2119.

Only standard primitives are used, each through its audited or widely used Rust crate:

| purpose | primitive | crate |
|---|---|---|
| authenticated encryption | XChaCha20-Poly1305 (24-byte nonce, 16-byte tag) | `chacha20poly1305` |
| password hashing | Argon2id, version 0x13 | `argon2` |
| hashing and key derivation | BLAKE3 (`hash`, `derive_key`) | `blake3` |
| randomness | operating system CSPRNG | `rand` (`OsRng`) / `getrandom` |

Every nonce is 24 bytes drawn fresh from the OS CSPRNG for each encryption. Nonces are never derived, counted or
reused. Every type of this code base that holds key material (`MK`, derived keys, `FK`, `RK`, the password, and
buffers of decrypted records) MUST erase it on drop (`zeroize`). Short-lived copies made inside the hashing,
cipher and decoding libraries are erased where the library offers a way (the `zeroize` features of every crypto
crate in the dependency tree are switched on). Erasure is best effort: the copies the database library makes while it reads its
key, and the copies the binding layer between Rust and Kotlin makes while the session key crosses it, cannot be
erased by this code. An attacker who can read the memory of a client process, unlocked or locked, is outside
the threat model of version 1. Text the user types (password, recovery key)
passes through platform text fields and string parameters that cannot be erased; a client keeps such text only
for the duration of the unlock call and never stores it.

## 1. Threat model

- The server, its disk and its backups are assumed readable by an attacker. They MUST learn nothing about file
  contents, names, folder structure, timestamps or which blobs form one file from the encrypted payloads.
  They do learn blob sizes and counts, request timing, and the correlations described below.
- To limit correlations beyond timing, the v1 single-file rule remains the default whenever Phase 3 batching
  or delta extensions are absent, disabled, or not applicable: a writer MUST NOT name two blobs of one file
  (chunks or thumbnail) in one request, uploads freshly encrypted blobs individually with `PUT` without
  asking first, and resumes a single file with individual `HEAD` or `PUT`. Phase 3 explicitly supersedes
  those v1 rules **only** in the following cases:
  - **Batch upload and fetch (`POST /v1/blobs/batch`, `POST /v1/blobs/fetch-batch`, when advertised):**
    supersedes individual `PUT` for small ciphertext blobs (`< 64 KiB`). Writers and readers MUST NOT place
    multiple chunks of the same large file in one batch request, and SHOULD mix micro-blobs from distinct
    files in shuffled order (separating a file's thumbnail from its data chunk when feasible; large chunks
    `>= 64 KiB` continue to use individual `PUT` requests on fresh uploads).
  - **Resume existence checks (`POST /v1/blobs/missing`):** supersedes individual `HEAD`/`PUT` resumes for
    multi-file queues and large single-file resumes. Multi-file resumes MUST shuffle ids across distinct
    files rather than grouping one file's chunks together. A single-file resume of more than 64 chunks MAY
    send that file's chunk ids to `POST /v1/blobs/missing` (this grouping is equivalent to timing correlation
    of one stream); a single-file resume of 64 or fewer chunks retains the v1 individual `HEAD`/`PUT` rule.
  - **Opt-in same-file delta overwrite (§5.4):** explicit v2 exception to §2's full re-key rule. It lets the
    server correlate unchanged blob ids that remain referenced across versions of the same file. Writers
    never deduplicate across files. Clients expose a toggle to disable delta overwrite when strict
    full-rekey unlinkability is required.
- A malicious server cannot forge or modify data without detection. It can withhold, reorder or replay log
  records; clients detect replay by record id but cannot detect withholding. This is accepted for a self-hosted
  server.
- Losing both the password and the recovery key loses the data permanently.

## 2. Keys

- **Master key `MK`**: 32 random bytes, generated once when the vault is created. It never changes in version 1.
- **`K_log`** = `blake3::derive_key("sSync v1 log record key", MK)`.
- **`K_local`** = `blake3::derive_key("sSync v1 local store key", MK)`. It encrypts the databases a client keeps
  on its own device (`CLIENT_API.md` §4). It never leaves the device and the server never sees anything
  encrypted with it.
- **`K_checkpoint`** = `blake3::derive_key("sSync v1 checkpoint key", MK)`. It encrypts the encrypted
  checkpoint cache (§7). A distinct domain from every other key, so checkpoint ciphertext cannot be replayed
  as any other kind of frame.
- **`K_header`** = `blake3::derive_key("sSync v1 header check key", MK)`. It authenticates the vault header (§3).
- **File key `FK`**: 32 random bytes, generated per file version by the writer and stored in that file's index
  entry. A new `FK` MUST be generated every time file content is (re-)encrypted. Resuming an interrupted upload of
  content that has not changed continues with the `FK` staged for it, and a chunk that is encrypted again under
  it gets a fresh nonce; when the content has changed, the staged key is discarded. A writer decides "has not
  changed" from the identity of the source it staged (device, inode, size, modification time and change time);
  any difference discards the staged key and everything staged with it.
- **Recovery key `RK`**: 32 random bytes, shown to the user once at vault creation.
  `KEK_rec = blake3::derive_key("sSync v1 recovery kek", RK)`.
  Text form: RFC 4648 base32, upper case, no padding (52 characters), written in groups of 4 separated by `-`.
  Parsers ignore case, `-`, spaces, tabs and line breaks (CR, LF), so a key pasted over several lines is
  accepted. Any other character outside the alphabet makes the text invalid.
- **Password**: `KEK_pw = Argon2id(password = NFC-normalized UTF-8 bytes, salt, m_kib, t, p) → 32 bytes`.
  The password is not trimmed or otherwise altered.

## 3. Vault header

Stored with `PUT /v1/vault`. UTF-8 JSON, no particular key order:

```json
{
  "format": "ssync-vault",
  "version": 1,
  "vault_id": "<32 hex>",
  "kdf": { "alg": "argon2id", "version": 19, "m_kib": 65536, "t": 3, "p": 1, "salt": "<32 hex>" },
  "wrap_password": { "nonce": "<48 hex>", "ct": "<96 hex>" },
  "wrap_recovery": { "nonce": "<48 hex>", "ct": "<96 hex>" },
  "check": "<64 hex>"
}
```

- `vault_id` is 16 random bytes. `salt` is 16 random bytes.
- The header is a closed schema, because `check` covers the values and not the bytes. A reader MUST reject as an
  invalid header, before running the KDF: bytes that are not valid UTF-8 or are longer than 4096 bytes; anything
  but one JSON object with exactly the seven members above, whose `kdf` is an object with exactly its six
  members and whose wraps are objects with exactly their two; a member that appears twice; an array where an
  object is expected; a number that is not a plain non-negative integer; hex that is not lowercase or not of the
  stated length. Member order and whitespace between tokens are free.
- The canonical form has the members in the order shown and no whitespace between tokens. Writers send it. A
  client stores a header on its own disk only in canonical form, written from the values it verified, never the
  bytes it received, so nothing that `check` does not cover reaches the disk.
- `wrap_password.ct` = XChaCha20-Poly1305(key `KEK_pw`, nonce, plaintext `MK`,
  AAD = `"sSync v1 wrap password"` ‖ `vault_id`). `ct` is 32 bytes of ciphertext plus the 16-byte tag.
- `wrap_recovery.ct` is the same with `KEK_rec` and AAD = `"sSync v1 wrap recovery"` ‖ `vault_id`.
- Writers use `m_kib = 65536`, `t = 3`, `p = 1`. Readers MUST reject headers with `format`/`version`/`alg` they do
  not know, or with parameters outside `16384 ≤ m_kib ≤ 262144`, `1 ≤ t ≤ 8`, `1 ≤ p ≤ 4`, before running the KDF.
  The limits keep a header chosen by the server from exhausting a phone's memory.
- A failed unwrap means "wrong password" (or wrong recovery key); it MUST NOT be reported as corruption.
- Changing the password re-wraps `MK` with a fresh salt and nonce and replaces the header with `If-Match`.
- Rotating the recovery key generates a fresh 32-byte `RK` and 24-byte nonce, re-wraps `MK` in `wrap_recovery`
  (keeping `kdf` and `wrap_password` unchanged), recomputes `check`, and replaces the header with `If-Match`.
- `check` = `blake3::keyed_hash(K_header, vault_id (16) ‖ u32_be(m_kib) ‖ u32_be(t) ‖ u32_be(p) ‖ salt (16) ‖
  wrap_password.nonce (24) ‖ wrap_password.ct (48) ‖ wrap_recovery.nonce (24) ‖ wrap_recovery.ct (48))`, 32 bytes.
  Every writer of a header computes it. It ties both wraps and the KDF parameters together under `MK`.
- After a successful unwrap, by password or by recovery key, the reader MUST verify `check` in constant time. A
  mismatch means the header was altered (for example the other wrap was replaced) and is reported as
  corruption, never as a wrong password; the vault does not unlock.
- A client that already holds `MK` (unlocked) MUST verify `vault_id` and `check` of a header it receives from the
  server before storing it in place of its own copy, and keeps its own copy when the check fails. The server
  can therefore not lock a device out of its local data with a made-up header. It can still serve an older
  genuine header; version 1 does not prevent that, so changing the password does not shut out someone who
  knows the old password and holds an old header.

## 4. Blobs

A blob id is BLAKE3-256 of the stored bytes (`PROTOCOL.md` §5). Clients MUST verify that downloaded bytes hash to
the requested id before using them.

### 4.1 Chunk blob (`0x01` and `0x02`) and adaptive chunk size

#### Version 1 (`0x01`)

A file's plaintext is cut into consecutive chunks of exactly `chunk_size` bytes; the last chunk holds the
remainder (1 to `chunk_size` bytes). An empty file has zero chunks. Writers use `chunk_size = 4194304` (4 MiB). The chunk ids of a file are
written in one record, so a file has at most 128,000 chunks: a writer refuses a file larger than 500 GiB.
Readers do not apply this limit; they accept any file entry that fits in a record. A writer never seals a
file entry whose chunk list does not have exactly the number of ids its size requires.
Readers accept `65536 ≤ chunk_size ≤ 8388608`.

```
chunk blob = 0x01 ‖ nonce (24) ‖ XChaCha20-Poly1305(key FK, nonce, plaintext chunk, AAD)
AAD        = "sSync v1 chunk" ‖ u64_be(chunk index, from 0) ‖ u64_be(file size in bytes)
```

Chunk `i` holds plaintext bytes `[i * chunk_size, min((i + 1) * chunk_size, size))`, so any byte range can be
read by fetching only the chunks that cover it.

#### Version 2 (`0x02`)

Phase 3 readers decode both `0x01` and `0x02`; they accept `65536 <= chunk_size <= 8388608` for v1 entries
(`format_version` 0 or 1) and `65536 <= chunk_size <= 16777216` for v2 entries (`format_version` 2). The
chunk layout, count, index and range rules above still apply. Version 2 writers choose the following default
`chunk_size`:

| File size | Default chunk size | Max chunks in tier |
|---|---|---|
| `< 256 MiB` | 4 MiB (`4,194,304` B) | 64 |
| `>= 256 MiB` and `<= 1 TiB` (`1,099,511,627,776` B) | 8 MiB (`8,388,608` B) | 131,072 |
| `> 1 TiB` and `<= 2 TiB` (`2,199,023,255,552` B) | 16 MiB (`16,777,216` B); requires `blob_16m_framed` (`PROTOCOL.md` §5) | 131,072 |

Version 2 writers enforce a per-file cap of **131,072 chunks** (`2^17`) and the v2 encoded log-record
plaintext limit in §5 (6 MiB), which preserves the exact binary tier maxima with no gap: up to exact `1 TiB`
at 8 MiB chunks, and up to exact `2 TiB` at 16 MiB chunks when the server advertises `blob_16m_framed`.
Without `blob_16m_framed`, a v2 writer MUST refuse files larger than `1 TiB` because a 16 MiB v2 chunk blob
(`16,777,216 + 46 = 16,777,262` bytes) exceeds the legacy `16,777,216`-byte blob limit. With
`blob_16m_framed`, a v2 writer MUST refuse files larger than `2 TiB`. Format v1 writers retain their
separate 128,000-chunk / 500 GiB / 4 MiB-record limits above. Writers always MUST fit each encrypted blob in
the negotiated wire limit; readers do not apply the writer's chunk-count cap.

```
chunk_v2 = 0x02 || flags (1) || plain_len (4, u32_be) || nonce (24) || XChaCha20-Poly1305(key CK, nonce, payload, AAD_v2)
AAD_v2   = "sSync v2 chunk" || vault_id (16) || flags (1) || u32_be(plain_len)
```

- `CK` is the 32-byte key selected by `FileInfo` for this chunk (§5.4). Each encryption uses a fresh nonce.
  The authenticated `LogRecord` binds the ordered chunk ids, size and `content_hash`; v2 chunk AAD does not
  bind the file size or chunk index, allowing unchanged chunks to be reused in a same-file overwrite.
- Bit 0 (`0x01`) of `flags` means the payload is one Zstd frame; otherwise the payload is raw plaintext.
  Bits 1 through 7 are reserved and MUST be zero. Readers reject non-zero reserved bits as corrupt.
- Writers skip Zstd for already-compressed media, archives, or stream-heavy PDFs (JPEG, HEIC, PNG, WebP,
  MP4, MOV, MKV, ZIP, 7z, GZ, ZSTD, and stream-heavy PDFs) and any data identified as incompressible by an
  entropy probe. For other inputs, keep compressed bytes only if `compressed.len() * 10 < plaintext.len() * 9`
  (strictly more than 10% saving).
- For index `i`, `chunk_len(size, chunk_size, i)` is the length of the plaintext range defined above.
  Before allocating output or decompressing, the reader MUST check that `plain_len` equals that expected
  length and is `<= chunk_size`. After authenticating the ciphertext, a streaming Zstd decoder MUST cap its window
  at `chunk_size` and output strictly at `plain_len`. Reject short output, any overshoot, incomplete frames,
  or trailing input (including a second frame). A raw payload must also be exactly `plain_len` bytes.

### 4.2 Thumbnail blob

```
thumb blob = 0x01 ‖ nonce (24) ‖ XChaCha20-Poly1305(key FK, nonce, JPEG bytes, AAD = "sSync v1 thumb")
```

The plaintext is a baseline JPEG, at most 512 pixels on its longer side, with EXIF orientation already applied
and no metadata. 1 byte to 1 MiB; a reader treats an empty or a longer plaintext as a damaged thumbnail. A thumbnail is optional; failure to create one MUST NOT fail the upload.

## 5. Log records

The index is the result of applying every log record in `seq` order.

```
record bytes = 0x01 ‖ nonce (24) ‖ XChaCha20-Poly1305(key K_log, nonce, plaintext, AAD)
AAD          = "sSync v1 log record" ‖ vault_id (16) ‖ record_id (16)
```

`record_id` is the value sent in `X-SSync-Record-Id`, 16 random bytes. The plaintext is the protobuf message
`LogRecord` below, encoded with `prost` derive macros (no `protoc`, no build script). Unknown fields are ignored.

```proto
syntax = "proto3";

message LogRecord {
  bytes  device_id      = 1;  // 16 random bytes, fixed per installation
  uint64 device_counter = 2;  // 1 for a device's first record, then +1 per record
  int64  created_at_ms  = 3;  // Unix milliseconds, informational
  string device_name    = 4;  // informational
  repeated Op ops       = 5;
}

message Op {
  oneof kind {
    PutNode    put    = 1;
    RemoveNode remove = 2;
  }
}

enum NodeKind {
  NODE_KIND_UNSPECIFIED = 0;
  NODE_KIND_DIR  = 1;
  NODE_KIND_FILE = 2;
}

message PutNode {
  bytes    id        = 1;  // 16 random bytes, never all-zero
  bytes    parent_id = 2;  // 16 bytes; all-zero means the root folder
  string   name      = 3;
  NodeKind kind      = 4;
  int64    mtime_ms  = 5;  // Unix milliseconds of the source file or folder
  uint64   base_seq  = 6;  // seq of the node version this write replaces; 0 for a new node
  FileInfo file      = 7;  // present if and only if kind == NODE_KIND_FILE
}

message RemoveNode {
  bytes  id       = 1;
  uint64 base_seq = 2;
}

message FileInfo {
  uint64 size         = 1;
  bytes  content_hash = 2;  // BLAKE3-256 of the whole plaintext
  bytes  file_key     = 3;  // FK, 32 bytes
  uint32 chunk_size   = 4;
  bytes  chunk_ids    = 5;  // concatenated 32-byte blob ids, in chunk order
  Thumb  thumb        = 6;  // optional
  Media  media        = 7;  // optional
  uint32 format_version = 8; // 0 or 1 = v1, 2 = v2
  repeated bytes key_slots = 9; // up to 16 additional 32-byte keys
  bytes chunk_key_slots = 10;  // optional; one slot byte per chunk, empty means all slot 0
}

message Thumb {
  bytes  blob_id = 1;  // 32 bytes
  uint32 width   = 2;
  uint32 height  = 3;
}

message Media {
  string mime        = 1;  // e.g. "image/jpeg", "video/mp4"
  uint32 width       = 2;  // 0 = unknown
  uint32 height      = 3;
  uint64 duration_ms = 4;  // 0 = not a timed medium or unknown
  int64  taken_at_ms = 5;  // capture time, Unix milliseconds; 0 = unknown
}
```

Writers put at most 1000 ops in one record and always write a folder before the nodes inside it. Plaintext
record size limits are separated by writer format: v1 writers emit at most **4 MiB** (`4,194,304` bytes) of
plaintext per record; Phase 3 v2 writers emit at most **6 MiB** (`6,291,456` bytes) of plaintext per record
before encryption. For a maximum-size v2 file, the encoded chunk IDs and key-slot fields occupy
`4,325,929` bytes. All remaining metadata and enclosing protobuf fields MUST fit in the remaining record
budget. If the encoded record exceeds the cap, the writer MUST refuse it before encryption. Encryption adds
41 bytes on the raw binary `POST /v1/log` wire; the server limit remains `8,388,608` bytes (`PROTOCOL.md` §7). A writer
MUST upload every blob a `PutNode` refers to, and receive a 2xx for each, before appending the record that
refers to them. A writer checks these limits and the 16-byte `device_id` before it encrypts a record, and
checks the encoded size before it allocates the plaintext. A reader skips a record with more than 1000 ops;
it accepts any plaintext size that fits one log record of `PROTOCOL.md` (up to `8,388,567` bytes plaintext).

### 5.1 Names

A valid name is 1 to 255 bytes of UTF-8 in Unicode NFC, is not `.` or `..`, and contains neither `/` nor U+0000.
Writers normalize to NFC before writing (macOS file systems return NFD). Sealing a record refuses a name that is
not valid, so a writer can never publish a name a reader would drop. The same holds for every operation:
sealing refuses an operation that section 5.2 would reject or drop for a reason visible in the record alone
(lengths of ids and keys, sizes, kinds, chunk counts), using the reader's own checks. A refusal that
depends on possible earlier history (for example a remove whose base seq no legal log could satisfy) is
definitive only when it holds for every legal log; the search counts every node the record itself can make
occupy a slot, also conflict copies the record's own ops create, before it charges a node to earlier records.
When the search cannot decide within its limit it may refuse, but says that the limit was reached. Names are case sensitive.

### 5.2 Applying records

State per node: all `PutNode` fields except `base_seq` (which only selects the rule below), `seq` (the seq of the record that last wrote it), `created_seq`, and a
`removed` flag. The root folder (all-zero id) always exists and cannot be written. Records are applied in `seq`
order and ops in their order inside the record. A record that fails authentication or decoding is skipped
entirely and reported; it never stops the log. An invalid op is skipped; the other ops still apply.

An op is **invalid** when: `id` or `parent_id` is not 16 bytes; `id` is all-zero; `kind` is unspecified; `name`
is not valid; `file` presence does not match `kind`; `content_hash` is not 32 bytes; `file_key` is not 32 bytes;
`chunk_size` is out of range; `chunk_ids` length is not `32 * ceil(size / chunk_size)`; `thumb` is present and
its `blob_id` is not 32 bytes; or the op would change the `kind` of an existing node. A record whose `device_id`
is not 16 bytes is skipped entirely, like a record that fails decoding.

Phase 3 adds these invalid-op checks for `FileInfo` (also applied when sealing, per §5.1):

- `format_version` is not one of `0`, `1`, `2`.
- `format_version` is `0` or `1` (v1) and `chunk_size` is outside `65536 <= chunk_size <= 8388608` (8 MiB).
- `format_version` is `2` (v2) and `chunk_size` is outside `65536 <= chunk_size <= 16777216` (16 MiB).
- `format_version < 2` and either `key_slots` or `chunk_key_slots` is nonempty.
- `key_slots` has more than 16 entries or any entry is not 32 bytes.
- `chunk_key_slots` is nonempty and its length differs from the chunk count or any byte exceeds
  `key_slots.len()`.

`PutNode`, node does not exist: create it with `seq = created_seq = record seq`.

`PutNode`, node exists:

1. If `base_seq == node.seq`, or the node is a folder, or `content_hash` equals the node's current
   `content_hash`: replace the node's fields, set `seq`, clear `removed`.
2. Otherwise two devices changed the same file without seeing each other. Both versions are kept. First the
   current version is copied to a new node:
   - `id = first 16 bytes of blake3::hash("sSync v1 conflict" ‖ node.id ‖ u64_be(node.seq))`
   - same parent, same fields, `seq = created_seq = record seq`
   - `name` = the old name with ` (conflict N)` inserted before the extension, `N` = the old `node.seq` in
     decimal. The extension is the part from the last `.` when that `.` is not the first character. If the
     result exceeds 255 bytes the stem is shortened at a character boundary. When the extension and the marker
     alone exceed 255 bytes, the stem is dropped and the extension is shortened from its end.
   - if a node with the derived id already exists (several stale writes to one node inside one record), the id
     is derived again from the taken id, `blake3::hash("sSync v1 conflict" ‖ taken_id ‖ u64_be(node.seq))`, up
     to 16 more times: 17 candidate ids are tried in all, the first one and 16 re-derivations. If every one is
     taken the op is invalid. A conflict copy is never overwritten by another copy; a later `PutNode` that names
     its id is an ordinary write under these rules.

   Then the incoming version replaces the node as in rule 1.

Parent handling, after every `PutNode`: if the parent does not exist, is a file, or the write would make the
node its own ancestor, the node's parent becomes the root. This is deterministic, so all devices agree.

`RemoveNode`: ignored unless the node exists and `base_seq == node.seq`. Otherwise set `removed` and
`seq = record seq`. A node is **visible** when neither it nor any ancestor is removed. Removal never deletes
blobs. Clients of the first release do not emit `RemoveNode`, but MUST apply it.

Two visible siblings may have the same name. That is not an error; user interfaces show the one with the higher
`created_seq` with a ` (2)`, ` (3)` … suffix. The suffix is appended after the whole name
(`a.jpg (2)`); siblings with the same `created_seq` are ordered by id. Display names are therefore not unique
either: two files named `a.jpg` and one really named `a.jpg (2)` show as `a.jpg`, `a.jpg (2)`, `a.jpg (2)`.
Nothing uses a display name as a key; a node is identified by its id.

### 5.3 Device counters

A client remembers the highest `device_counter` seen per `device_id` and reports a gap or a repeat as a warning.
It does not reject the record: `seq` order alone defines the index.

### 5.4 Phase 3 `FileInfo` and same-file delta overwrite

`format_version` 0 (including absent) or 1 uses v1 chunk blobs and `file_key`; version 2 uses v2 chunk
blobs. For v2, slot 0 is `file_key`; slot `k > 0` is `key_slots[k - 1]`. An empty `chunk_key_slots`
selects slot 0 for every chunk; otherwise byte `i` selects the slot for chunk `i`. All key slots are
zeroized on drop and redacted in debug output. Thumbnails use `file_key` and the unchanged §4.2 format.
Server capabilities describe wire support, not whether other clients can read v2 entries; a writer must
not assume older clients can read them.

- Delta overwrite requires opt-in, a v2 base version of the same node, and a file size of at least **8 MiB**
  (`8,388,608` bytes). It is the v2 exception to §2's full file re-key rule: it reuses the
  `(blob_id, old key slot)` of an unchanged chunk and retains its key. Changed and new chunks are encrypted
  using one freshly generated 32-byte key appended to `key_slots`, with a fresh nonce per chunk. Reuse must
  satisfy the expected chunk length of the new entry. Never reuse an independently uploaded file's chunks.
- Full re-key instead when delta is disabled, the file is smaller than 8 MiB, `key_slots.len() >= 16` in the
  base entry, or more than 50% of chunks changed. Re-encrypt all chunks under a fresh `file_key` and clear
  both slot fields; no old chunk ids are carried forward. V1 chunks must be re-encrypted rather than reused
  as v2 chunks.
- Plaintext BLAKE3 chunk fingerprints used to detect changes are cached strictly inside SQLCipher
  `store.db` under `K_local`, keyed by `(node_id, node_seq)`. They are never sent to the server, included
  in log records or stored in a sidecar; only fingerprints for the authenticated base version may drive reuse.

**Re-publishing an unchanged version** (rename, move, a folder sync's rename): the new `PutNode` carries
the `FileInfo` of the version it replaces field for field — `format_version`, `file_key`, `key_slots`,
`chunk_key_slots`, `chunk_size` and `chunk_ids` are the bytes of the authenticated source record, never
rebuilt from index columns and never relabelled — so every chunk still opens under the key slot and blob
version it was sealed with. A record that carries a v2 entry is a v2 writer record: it MUST be sealed with
the v2 writer limits and the v2 writer's file checks, under the server's `blob_16m_framed` capability, which
the writer asks for before sealing; the v1 writer refuses every v2 entry and its 4 MiB budget cannot hold
the largest v2 manifests. A record holding only v1 entries keeps the v1 writer limits, whatever its ops
would fit under the larger budget. A v2 writer refusal (for example a 16 MiB-chunk entry when the server
does not advertise `blob_16m_framed`) or a capability probe that fails leaves nothing behind: no record is
appended, the node keeps its name and parent, and the device counter is not consumed.

**Constructing a legacy entry:** `format_version` 0 (or 1), a fresh 32-byte `file_key`, `chunk_size` in
the v1 reader range, `chunk_ids` of exactly `32 * ceil(size / chunk_size)` bytes, and `key_slots` and
`chunk_key_slots` empty. A slot field that is not empty on a v1 entry is an invalid op: the reducer skips
it and no writer seals it. Never carry `format_version` or slot fields over from a v2 entry whose chunks
were re-encrypted as v1, and never mark a v1 entry as v2: its `0x01` chunk blobs are refused under a v2
entry. The sealing checks (`seal_record`, `seal_record_v2`) apply the reader's own rules, so a malformed
manifest fails the write before anything is appended.

## 6. Integrity checks a reader performs

- blob bytes hash to the blob id;
- AEAD authentication of every chunk, thumbnail and record, with the AAD above;
- decrypted chunk length equals the expected length for its index and the file size;
- when a whole file is read, BLAKE3 of the plaintext equals `content_hash`.

Any failure is an error returned to the caller. Unauthenticated plaintext is never returned.

## 7. Encrypted checkpoint cache

The checkpoint cache is an optional, per-vault publication a client keeps on the server: the complete
server-derived catalog state at one sequence number, sealed. A checkpoint is **a hint, never authority**:
it exists so a fresh device can reach the current state without replaying the whole log, and every consumer
still verifies the served log and replays the tail itself. It is never a substitute for history and never a
backup; a client that cannot use it falls back to a full replay and loses nothing.

The server stores four opaque values per vault — sealed state bytes, a sequence number, the vault header
ETag the publication was made against, and the prefix digest — plus the `ETag` of the stored bytes, which
MUST equal the lowercase hex BLAKE3 hash of the sealed bytes. Publication is one compare-and-swap: a writer
reads the current slot, sends `If-Match` with the served `ETag` (omitting it only when the slot is empty),
and the server replaces the slot only when the sequence does not regress. A write whose reply is lost is
never retried blind; the writer reads the slot back and accepts only an exactly matching publication or a
newer one from another device.

### 7.1 Prefix chain

`D_0 = BLAKE3("ssync/checkpoint-prefix/1")`, and `D_i = BLAKE3(D_{i-1} || frame_i)` where `frame_i` is the
exact frame the server stores at position `i`: `seq` (8 bytes, big-endian) `||` payload length (4 bytes,
big-endian) `||` record id (16 bytes) `||` payload bytes. The chain is computed only over frames that
authenticated successfully; a consumer recomputes the chain through a claimed sequence from the frames the
server actually serves and refuses a publication whose sealed prefix differs. This is what binds a
publication to *this* server's history, not merely to this vault's keys: valid ciphertext produced at the
same height on a forked history fails here.

### 7.2 Sealed envelope

The sealed publication is `1-byte version (1) || 24-byte fresh nonce || ciphertext || 16-byte tag`,
XChaCha20-Poly1305 under `K_checkpoint`. The AAD authenticates every publication binding:

```
AAD = "ssync/checkpoint/1" || vault_id (16) || u64be(seq) || prefix digest (32) || header digest (32)
```

`header digest` is BLAKE3 of the exact canonical vault header bytes this client verified (§3). A
publication sealed against another header cannot be opened by a consumer of this header. There is no
plaintext version field outside the state encoding: an unsupported encoding is a clean "ignore the hint",
never an error.

### 7.3 State encoding (`STATE_VERSION = 1`, reducer version 1)

The plaintext is a deterministic big-endian encoding of the reduced state. Layout:

```
u8    state version (exactly 1; any other value is refused before any allocation)
u32   reducer version (exactly 1; a bootstrap refuses a state written by a reducer it does not implement)
u64   seq          — the sequence the state is the state of; repeats the AAD binding
16    vault_id     — repeats the AAD binding
32    prefix       — repeats the AAD binding
32    header digest— repeats the AAD binding
then four sections, each introduced by its one-byte section id:
  1 nodes:     u64 count, then per node:
               id(16) parent(16) name lp display lp kind u8 mtime i64 seq u64 created u64
               removed u8 visible u8 src-present u8 [src-seq u64 src-op u32] size u64 mime lp
               width u32 height u32 duration u64 taken i64 thumb-present u8 [thumb(32)]
  2 chunks:    u64 count, then per chunk: node(16) idx u32 blob(32) plain_len u64
  3 seen:      u64 count, then per record: seq u64 rid(16) payload-present u8 [payload lp]
  4 counters:  u64 count, then per device: device(16) highest u64
```

`lp` is a `u32` big-endian byte length followed by that many bytes (`name`, `display`, `mime`, payloads);
strings are UTF-8 and decoding is exact. `seen` keeps the encrypted payload bytes only for records a still-
referenced file version points into (§5), so a replayed state can serve `FileInfo` without the log. The
encoding is deterministic for equal states. Every count is bounded by the bytes remaining before any row is
read, a damaged stream fails at its section header or count instead of misreading rows, and trailing bytes
are an error. Device-local columns (pin state, local availability, the replay cursor) never enter the state.

The sealed bytes MUST fit the `max_checkpoint_bytes` the server advertises in its storage features; a
publisher that exceeds the bound reports "too large" instead of truncating anything.

### 7.4 What a consumer verifies before it trusts a checkpoint

- the bearer may not even read the slot until the operator has opted into trusting the publisher for the
  session; a shared bearer alone is never such a trust decision;
- the slot must be bound to the exact header this session verified, at a non-zero sequence within the
  served head (sampled before anything is derived from the hint);
- the AEAD must open with every AAD binding intact, and the plaintext must repeat those bindings exactly;
- the prefix digest must equal the chain recomputed through the sealed sequence over the served frames
  (§7.1);
- the install and the tail replay then run in a private scratch catalog that is discarded atomically unless
  it validates end to end; the live catalog receives the final state in one transaction, or stays empty and
  a full replay runs.

A consumer that finds any disagreement ignores the checkpoint and replays from zero. It never treats a
hostile or damaged checkpoint as an error condition of the sync.

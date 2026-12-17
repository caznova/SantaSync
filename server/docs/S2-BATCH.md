# S2 implementation notes

Wire contract: `docs/PROTOCOL.md`, frozen from client `7c0131c` (byte-identical).

The integrated v1 router advertises revision 3 and `batch_blobs`, `fetch_batch`,
`blob_16m_framed`, `packfile`, and `h2`; `gc` and `checkpoint` appear only when
enabled. `h2` describes the listener's HTTP/2 support, including prior-knowledge
h2c; TLS/ALPN remains the reverse proxy's responsibility. The managed router
keeps its original health body.

## Publication

Batch ingress incrementally decodes 36-byte headers across arbitrary body
boundaries. Every occurrence, including duplicates and already-stored IDs, has
its wire digest checked. Micro-blobs use bounded in-memory staging with disk
fallback; disk stages are synced and read back. Invalid framing or a wire hash
mismatch drops all staging without publication.

The commit prepares IDs under prefix-shard locks, then runs a covering fence
before indexing new blobs. Loose blobs share a directory sync per `aa/bb` leaf;
micro-blobs share the pack fence (see `PACK_STORAGE.md`). Readers do not see
unfenced new entries. Existing canonical bytes are verified, never overwritten
by this endpoint; corruption fails closed. Legacy single PUT retains its repair
semantics. Ancestor-directory creation and pre-existing damage bookkeeping may
need their own durability fences.

A dispatched commit owns the upload permit, space reservation, active-upload
bracket and directory lease through completion even if its request disappears.
As specified, an I/O failure can leave durable partial progress; retry by ID.

## Fetch resources

A fetch parses at most 64 KiB under parser admission, validates all IDs, and
plans at most 256 entries and a 32 MiB prefix. Planning opens and closes each
source in turn. Emission opens only the current source and sends budget-owned
chunks of at most 64 KiB (headers: 37 bytes). There is no response-sized buffer,
256-descriptor fan-out, or scratch-disk response. Cancellation drops the stream;
revocation or a source disappearing/changing length aborts emission rather than
returning a falsely complete response. Missing entries retain their planned
status and order; duplicates each consume a frame. Clients verify payload hashes
as required by the protocol.

## Tests

- `tests/cases/batch.rs`: wire rejection/atomicity, duplicates/retry/restart,
  discovery, strict JSON, caps, maximum blob, ordered missing and empty replies,
  prefix truncation, auth, upload admission, disconnected ingress/fetch streams.
- `blobs.rs` batch tests: byte-at-a-time input, one covering sync, failed-sync
  invisibility, cancellation cleanup of private staging.
- `ssync-conformance/src/batch.rs`: capability-gated external wire conformance.

Existing workspace tests continue covering legacy repair, managed isolation,
revocation, audit emission, disk admission, bounded reply leases and shutdown.

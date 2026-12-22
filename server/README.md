# sSync Server

**English** | [ภาษาไทย](README.th.md) · [← Back to SantaSync Root](../README.md)

> **High-throughput, zero-knowledge encrypted blob and append-only journal server written in Rust for self-hosted personal cloud synchronization.**

`server/` is the self-hosted storage backend of **SantaSync**, engineered to store large file archives and multi-terabyte encrypted vaults reliably on your own Linux or macOS hardware. By design, the server operates strictly on opaque ciphertext blobs and authenticated append-only catalog records — it holds zero encryption keys, performs zero cryptographic decryption, and learns nothing about filenames, directory structures, metadata, or file contents even under complete disk or backup compromise.

All encryption, key derivation, chunking, indexing, and user interfaces live in the sibling [`../client/`](../client/) workspace. The two workspaces share zero runtime code and interoperate solely through the versioned HTTP wire contract in [`docs/PROTOCOL.md`](docs/PROTOCOL.md).

---

## Highlights & Core Capabilities

### 1. Strict Zero-Knowledge Architecture
- **Blind Ciphertext Storage:** Stores only three opaque artifacts: an `ETag` / `If-Match`-fenced JSON vault header, an append-only sequence of encrypted catalog records, and content-addressed/random-ID encrypted blobs.
- **Clean Repository Boundary:** Zero shared Rust crates with `sSync-client`; wire compatibility is enforced by an independent conformance test suite (`crates/ssync-conformance`) against [`docs/PROTOCOL.md`](docs/PROTOCOL.md) and [`docs/SERVER_CONTRACT.md`](docs/SERVER_CONTRACT.md).

### 2. Crash-Safe Hybrid Storage Engine
- **Append-Only Catalog Journal:** Sequenced, checksummed binary journal with atomic cursor progression, real-time long-poll change notifications for connected devices, and deterministic valid-prefix recovery (`ssync-server recover`).
- **256-Shard Loose Store & High-Density Micro-Blob Packs:** Combines 256-way prefix-sharded loose object storage (with grouped durability fences for multi-megabyte chunks) and **Pack Storage** ([`docs/PACK_STORAGE.md`](docs/PACK_STORAGE.md)) for small ciphertext objects (`< 64 KiB`), complete with torn-tail startup recovery and background superseded-segment compaction.

### 3. High-Throughput HTTP/2 & Batch Wire Protocol (Revision 3)
- **Unified HTTP/1.1 & `h2c` Listener:** Serves both HTTP/1.1 and prior-knowledge HTTP/2 (`h2c`) on a single socket with tuned stream/connection windows, idle/slowloris timeouts, and bounded body discard after HTTP refusal.
- **Batch & Range Operations:** Supports framed micro-blob batch uploads (`POST /v1/blobs/batch`), batch fetches (`POST /v1/blobs/fetch-batch`), missing-blob resume negotiation (`POST /v1/blobs/missing`), and byte-range (`Range`) streaming for instant media playback.

### 4. Encrypted Checkpoints, Two-Phase GC & Bit-Rot Scrubbing
- **Fast Client Bootstrap Checkpoints:** Optional publisher-restricted checkpoint extension (`--enable-checkpoint`) allowing newly joined client devices to start from a verified snapshot rather than replaying the full historical log from sequence `0`.
- **Two-Phase Garbage Collection & Managed Store:** Safe mark/plan and grace-period sweep lifecycle (`--enable-gc`, `--enable-gc-sweep`) as well as managed-store reservation and sealed-manifest reclaim (`--enable-managed`), ensuring active writers and in-flight uploads are never collected prematurely.
- **Continuous & Offline Integrity Verification:** Background bit-rot scrubbing alongside offline `verify` and locked `compare-copy` commands to validate backups and storage migrations.

### 5. Hardened Access Control & Operational Telemetry
- **Filesystem Ownership Enforcement (`ssync-ownership`):** Verifies exclusive `0700` directory permissions, rejects symlinks via `openat(..., O_NOFOLLOW)`, and enforces single-link, tightly permissioned (`0600`/`0400`) credential files.
- **Role-Separated Credentials & Zero-Downtime Rotation:** Supports named bearer credentials separating read-write, read-only, checkpoint publisher, and GC operator privileges, evaluated in constant time (`subtle`) and reloadable live via `SIGHUP`.
- **Admission Control & Observability:** Optional token-bucket rate limiting, concurrent upload admission caps with `Retry-After` signaling, free-disk space watermarks (`--enable-limits`), structured JSON audit logging (`--audit-json`), and live operational metrics (`--ops-stats`).

### 6. Multi-Vault, Devices & Offsite Copies (all opt-in)
- **Multi-Vault & Quotas:** Isolated vaults under `/vaults/<id>/`, each with its own data, credentials and logical quota.
- **Device Management:** Single-use pairing codes, per-device tokens, last-sync times and live revocation.
- **Replication & S3/R2 Backup:** Zero-knowledge pull replication and incremental S3-compatible backup/restore.

---

## System Ecosystem

| Repository | Role |
|---|---|
| **[`server/`](README.md)** *(this workspace)* | Zero-knowledge Rust HTTP/1.1 & HTTP/2 storage server, append-only journal, sharded loose + pack blob engine, conformance suite, and deployment/backup tooling. |
| **[`../client/`](../client/README.md)** | Client-side Rust cryptographic core (XChaCha20-Poly1305, Argon2id, BLAKE3, SQLCipher), `ssync` CLI, and native apps for **macOS**, **Windows**, **iOS**, and **Android**. |

---

## Workspace Layout

```text
sSync-server/
├── crates/
│   ├── ssync-server/        # Production HTTP/1.1 & HTTP/2 storage server and offline maintenance CLI
│   ├── ssync-ownership/     # Hardened directory/file ownership, mode, and O_NOFOLLOW verification crate
│   ├── ssync-conformance/   # Wire-level protocol and durability conformance test suite
│   └── ssync-storage-q1/    # Storage engine invariant, crash-cut, and pack benchmark harnesses
├── deploy/                  # Docker Compose configs, token generator, atomic backup, verify & restore scripts
├── docs/                    # Protocol spec, server contract, pack storage format, and operator runbooks
└── Dockerfile               # Reproducible multi-stage Linux release container build
```

---

## Quick Start

### Prerequisites
- **Rust** `1.90+` (Edition 2024) via `rustup`, or **Docker** with Compose v2

### 1. Build & Run Natively

```sh
# Build the release server binary
cargo build --release --locked -p ssync-server

# Prepare exclusive 0700 storage and generate a bearer token
mkdir -p -m 0700 ./ssync-data ./ssync-etc
./deploy/gen-token.sh > ./ssync-etc/tokens
chmod 0600 ./ssync-etc/tokens

# Start ssync-server (place behind a private VPN/LAN or TLS reverse proxy for remote access)
./target/release/ssync-server \
  --data-dir ./ssync-data \
  --listen 127.0.0.1:8787 \
  --tokens-file ./ssync-etc/tokens \
  --enable-checkpoint \
  --enable-limits \
  --ops-stats
```

Verify server liveness:

```sh
curl -sS http://127.0.0.1:8787/v1/health
```

### 2. Run with Docker Compose

```sh
cp deploy/.env.example deploy/.env
# Edit deploy/.env to configure paths, port binding, and token file location
docker compose -f deploy/compose.yaml up -d --build
```

### 3. Offline Verification, Backup & Recovery

```sh
# Verify journal and blob store integrity while the server is stopped
./target/release/ssync-server verify --source-stopped --data-dir ./ssync-data

# Compare a backup snapshot against the locked source directory
./target/release/ssync-server compare-copy ./ssync-data ./ssync-backup

# Finalize a staged restore before starting the service
./target/release/ssync-server finish-restore --data-dir ./ssync-restored

# Recover the valid journal prefix after unexpected storage damage
./target/release/ssync-server recover --data-dir ./ssync-data
```

### 4. Named Vaults, Replication & S3 Backup

```json
{ "vaults": [ { "id": "work", "data_dir": "/srv/ssync/work", "quota_bytes": 1073741824,
  "tokens_file": "/etc/ssync/work.tokens", "enable_devices": true, "enable_replication": true } ] }
```

Unset per-vault options inherit the top-level flags, except the quota. Pass the file with `--vaults-config`.

```sh
# Pull a verified replica (for a named vault, use https://host/vaults/<id>)
ssync-server replicate --from https://host --token-file ./token --data-dir ./replica --follow

# Incremental S3/R2 backup of a stopped server, and restore into an empty directory
ssync-server backup-s3 --source-stopped --data-dir ./ssync-data --s3-config ./s3.json
ssync-server restore-s3 --data-dir ./ssync-restored --s3-config ./s3.json
```

The S3 config is a private (`0600`) JSON file: `endpoint`, `region`, `bucket`, `access_key_id`, `secret_access_key`, and optional `prefix`, `path_style`, `ca_file`. The device registry is not replicated or backed up.

---

## Configuration Reference

| CLI Flag | Environment Variable | Description |
|---|---|---|
| `--data-dir <PATH>` | `SSYNC_DATA_DIR` | Exclusive `0700` data directory of the root vault *(required without named vaults)* |
| `--vault <id>=<PATH>[:quota=<bytes>]` | `SSYNC_VAULT` | Named vault served at `/vaults/<id>` (repeatable) |
| `--vaults-config <PATH>` | `SSYNC_VAULTS_CONFIG` | Private (`0600`) JSON file of named vaults with per-vault options |
| `--quota-bytes <N>` | `SSYNC_QUOTA_BYTES` | Logical quota of the `--data-dir` vault (`507` when exceeded) |
| `--enable-devices` | `SSYNC_ENABLE_DEVICES` | Device pairing, last-sync times and revocation (`/v1/devices`) |
| `--enable-replication` | `SSYNC_ENABLE_REPLICATION` | Serve `/v1/replication/*` for `replicate` |
| `--s3-backup-config <PATH>` | `SSYNC_S3_BACKUP_CONFIG` | Background S3/R2 backup of the `--data-dir` vault only |
| `--listen <ADDR>` | `SSYNC_LISTEN` | Bind socket address (default: `127.0.0.1:8787`) |
| `--tokens-file <PATH>` | `SSYNC_TOKENS_FILE` | Bearer token allowlist file (`0600`, mutually exclusive with `--named-tokens-file`) |
| `--named-tokens-file <PATH>` | `SSYNC_NAMED_TOKENS_FILE` | Role-aware named credential file (`SIGHUP`-reloadable) |
| `--enable-checkpoint` | `SSYNC_ENABLE_CHECKPOINT` | Enable encrypted checkpoint storage endpoints |
| `--checkpoint-publishers-file <PATH>` | `SSYNC_CHECKPOINT_PUBLISHERS_FILE` | Allowlist of bearer credentials permitted to publish checkpoints |
| `--enable-gc` | `SSYNC_ENABLE_GC` | Enable two-phase garbage collection plan endpoints |
| `--enable-gc-sweep` | `SSYNC_ENABLE_GC_SWEEP` | Enable physical GC sweep execution (v2/pack-capable directories) |
| `--gc-operators-file <PATH>` | `SSYNC_GC_OPERATORS_FILE` | Allowlist of bearer credentials permitted to run GC operations |
| `--managed-store` / `--enable-managed` | `SSYNC_MANAGED_STORE` / `SSYNC_ENABLE_MANAGED` | Serve a managed-format store (`init-managed`) with reservations and sealed sweeps |
| `--enable-limits` | `SSYNC_ENABLE_LIMITS` | Enable request rate buckets, upload concurrency caps, and disk-space watermarks |
| `--ops-config <PATH>` | `SSYNC_OPS_CONFIG` | Path to operational limits and scrub configuration file |
| `--ops-stats` | `SSYNC_OPS_STATS` | Expose operational counters on the authenticated server stats endpoint |
| `--audit-json` | `SSYNC_AUDIT_JSON` | Emit structured JSON security and operational audit events |

---

## Technical Documentation

| Document | Description |
|---|---|
| [`docs/PROTOCOL.md`](docs/PROTOCOL.md) | Normative HTTP wire protocol shared with `sSync-client` |
| [`docs/SERVER_CONTRACT.md`](docs/SERVER_CONTRACT.md) | Server durability guarantees, crash-consistency invariants, and admission semantics |
| [`docs/PACK_STORAGE.md`](docs/PACK_STORAGE.md) | Micro-blob pack storage layout, torn-tail recovery rules, and background segment compaction |
| [`docs/DEPLOY.md`](docs/DEPLOY.md) | Comprehensive operator guide for deployment, journal layout, backups, verification, and disaster recovery |
| [`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md) | Platform behavior notes, exact CLI flag matrix, credential file hardening, and verified restore workflows |

---

## Related Workspace & License

- **[`../client/`](../client/README.md)** — Unified Rust cryptographic core, `ssync` CLI, and native client apps for macOS, Windows, iOS, and Android.
- **License:** [MIT License](../LICENSE)

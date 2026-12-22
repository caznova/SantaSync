# Deployment and platform notes (server5)

> Phase 3 candidate: **HOLD / no deployment authorized**. The pack-aware binary
> changes disk compatibility. Read [PACK_STORAGE.md](PACK_STORAGE.md) before any
> backup/restore or software rollback; never open a packed directory with a
> pre-pack server. The prior deployment notes below do not qualify Phase 3.

This file records deployment facts a reviewer needs: the exact flag spellings, the
platform behaviours that touch verification walks, the named-credential file
hardening, and the restore paths. It documents code as it exists at this revision
and states plainly what has and has not been re-run. The operator-facing install
guide remains `docs/DEPLOY.md` (Thai); this file is the reviewer-facing evidence
companion.

## Exact CLI spellings (long flags and env)

| Flag | Env | Meaning |
| --- | --- | --- |
| `--data-dir` | `SSYNC_DATA_DIR` | data directory (required) |
| `--listen` | `SSYNC_LISTEN` | socket address, default `127.0.0.1:8787` |
| `--tokens-file` | `SSYNC_TOKENS_FILE` | legacy bearer token file |
| `--named-tokens-file` | `SSYNC_NAMED_TOKENS_FILE` | named credential file (exclusive with the legacy file) |
| `--enable-checkpoint` | `SSYNC_ENABLE_CHECKPOINT` | opt-in checkpoint extension |
| `--checkpoint-publishers-file` | `SSYNC_CHECKPOINT_PUBLISHERS_FILE` | publisher bearer allowlist for checkpoint writes |
| `--enable-gc` | `SSYNC_ENABLE_GC` | opt-in GC plan surface |
| `--enable-gc-sweep` | `SSYNC_ENABLE_GC_SWEEP` | sweep enable (refused on a version 1 directory) |
| `--managed-store` | `SSYNC_MANAGED_STORE` | managed store format (refused on a version 1 directory) |
| `--enable-managed` | `SSYNC_ENABLE_MANAGED` | serve a managed-format store (reservations and sealed sweep; exclusive with the v1 extensions above) |
| `--gc-operators-file` | `SSYNC_GC_OPERATORS_FILE` | GC operator bearer allowlist |
| `--enable-limits` | `SSYNC_ENABLE_LIMITS` | request admission limits (upload admission, buckets, disk observation) |
| `--audit-json` | `SSYNC_AUDIT_JSON` | JSON audit log |
| `--ops-stats` | `SSYNC_OPS_STATS` | operational statistics endpoint |
| `--ops-config` | `SSYNC_OPS_CONFIG` | ops configuration file |
| `--enable-replication` | `SSYNC_ENABLE_REPLICATION` | serve the read-only `/v1/replication/*` routes |
| `--s3-backup-config` | `SSYNC_S3_BACKUP_CONFIG` | private (0600/0400) JSON file; back up to S3 while serving |
| `--s3-backup-interval-secs` | `SSYNC_S3_BACKUP_INTERVAL_SECS` | live backup interval, default `3600` |

Note the `--ops-config` row deliberately: the ops configuration flag is `--ops-config`
(`SSYNC_OPS_CONFIG`). Earlier plans and signals referred to a
`--ops-config-file` spelling; that spelling does not exist in this binary and
must not be treated as an acknowledged rotation. Subcommands:
`init-managed --data-dir` (create a managed-format directory from a previously
absent path — writes only the versioned `format` marker `ssync-managed 1`; it
never converts an existing directory, and a server opens it only with the
separate opt-in `--enable-managed`, which serves protocol §11 and sweeps only
on explicit seal + reclaim calls), `finish-restore --data-dir`, `compare-copy
<source> <copy>`, `recover --data-dir`, `verify [--source-stopped] --data-dir`,
`replicate --from --token-file --data-dir [--tls-ca] [--follow] [--interval-secs]`,
`backup-s3 --data-dir --s3-config [--source-stopped]`,
`restore-s3 --data-dir --s3-config [--manifest]`.

With named vaults, `--enable-replication` is inherited per vault (`enable_replication` in `--vaults-config` overrides it),
and `--s3-backup-config` backs up the `--data-dir` vault only.

## macOS mount exclusions

Blob verification and read-back walks skip dot-prefixed **regular files**
(`blobs::dot_file`): macOS and its services create files such as `.DS_Store`,
`._*` AppleDouble entries or `.Spotlight-*` inside volumes, and a walk that
counted them would mis-report a healthy store. The exclusion applies to file
entries only: a dot-prefixed *directory* is still walked, and non-dot
platform litter is still reported. `ssync-server verify` prints a
`note: skipping …` line for each excluded entry so the operator can see what
the walk ignored.

Scope of this evidence: the exclusion is recorded from the code at this
revision (`blobs.rs`, `verify.rs`, `readback.rs`). A complete macOS claim
additionally needs a re-run on a supported, isolated host with a real mounted
volume; that re-run has **not** been performed for this branch and is listed
as open.

## Named credential file hardening

The named tokens file is never opened through its path after resolution. The
parent directory is opened as a directory handle (must be owned by the
service account or root, and not world-writable without the sticky bit), and
the file is opened with `openat(…, O_NOFOLLOW)`: a symlink at the configured
path is refused, the opened handle must be a regular file with exactly one
link, owned by the service account or root, with mode `0600` (or `0640` in a
trusted group, or `0400`), and at most the configured maximum size. Rotation
is by SIGHUP after the staged file is published by rename in the same parent
directory; a refused reload leaves the last valid policy live and reports a
sanitized outcome (never file contents, digests or row text).

## Restore paths and what is recorded

The verified restore flow is: copy the stopped store (`compare-copy` checks
contents and namespace of the copy against the locked source), validate the
copy offline (`verify`), finalize a staged restore as the service account
(`finish-restore`), and only then start a server on the restored directory.
A damaged journal is preserved with `recover`, which keeps the valid prefix
and stops serving. These paths are exercised by the unit and integration
suites of this revision (`store.rs`, `verify.rs`, the `tests/` suites); the
operator-facing runbook with host commands is `docs/DEPLOY.md` and the
`deploy/` scripts. Evidence tying a specific host run to these exact
versions (native versus Compose lock namespaces, named-file parent-mount
rotation) is **not** included here and remains open work on a supported
isolated host.

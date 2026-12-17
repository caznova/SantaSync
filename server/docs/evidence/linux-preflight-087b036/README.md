# Linux container preflight at `087b036` (server source identical to `3e29cc7`)

**Runner exit 0; 8/8 checks exit 0. Preflight only.** This is disposable
Docker-VM tooling evidence per `qualification/LINUX_CHECKS.md`. It is not
native Linux storage, power-loss, quota, performance, deployment, or Q1/Q2
evidence, and it closes none of those gates.

## Run

| Item | Value |
|---|---|
| Source | `git archive --format=tar 087b036`, 317 entries, SHA-256 `6bb55b955a6faa2610cad70fe10255ea691f66a5ef2e63459ff39c37048d5a8c` (digest and entry count reproduced from git while writing this file) |
| Server code | `git diff 3e29cc7 087b036 -- crates Cargo.toml Cargo.lock deploy qualification` is empty |
| Image | `ssync-linux-checks:087b036-lp`, ID `sha256:fa59dc70e182d399c5e9382cf996be5c2ba62fb497a00ac65f62568e27d44ec2`, built from `qualification/Dockerfile.linux-checks` |
| Container | `ssync-linux-check-087b036-lp`, user `0:0`, `sleep infinity`, no binds, no volumes, `Mounts: []`; source delivered with `docker cp`; removed after collection |
| Platform | `aarch64`, `7.0.14-linuxkit` (Docker 29.9.3 VM on the Mac Studio), overlay2 |
| Toolchain | rustc 1.90.0 (`1159e78c4`), cargo 1.90.0, rustfmt 1.8.0, clippy 0.1.90 |
| Runner | `bash qualification/linux-checks.sh /evidence` as container root; it re-runs the suites as uid/gid 10001 (`checker`) |
| Pipeline | `pipe_mxcft995pid3`, task `linuxpre` |

## Results, recounted from the original logs

| Check | Exit | Recount |
|---|---:|---|
| toolchain | 0 | root and `uid=10001(checker)` both present |
| fmt | 0 | empty log |
| clippy (`--workspace --all-targets --all-features -D warnings`) | 0 | 0 `warning`, 0 `error` lines |
| parallel-root (`cargo test --workspace --all-features --locked --offline`) | 0 | 19 result blocks, **547 passed / 0 failed / 0 ignored** |
| permission-root | 0 | 1 passed, 354 filtered; prints `SKIP: mode 0555 denial requires non-root (euid=0)`, so it is **not** denial coverage |
| parallel-nonroot (uid 10001) | 0 | 19 result blocks, **547 passed / 0 failed / 0 ignored**, 0 `SKIP` |
| permission-nonroot (uid 10001) | 0 | 1 passed, 354 filtered, 0 `SKIP`: the denial assertions ran |
| fd-repeat (uid 10001) | 0 | 20 × 18 `gc_inventory` tests at 16 threads, **360 passed / 0 failed** |

Total across the five test invocations: 1,456 passed, 0 failed, 0 ignored.
The runner's own exit (`runner.exit=0`) appears only in the raw pipeline log;
`runner.out` here lists the eight per-check exits.

### Why 547 here and 550 on macOS

The macOS workspace sweep ([`../workspace-regress-087b036.txt`](../workspace-regress-087b036.txt))
has 550 tests. The difference is platform `cfg`, not skipped or failed tests:

| Binary | macOS | Linux | Cause |
|---|---:|---:|---|
| `ssync_ownership` unit | 7 | 6 | 4 `darwin::tests::*` out, 3 `linux::tests::*` in |
| `ssync_server` lib | 356 | 355 | `packfile::tests::darwin_acl_write_grants_refuse_pack_access` is Apple-only |
| `tests/server.rs` | 95 | 94 | `storage_contract::unremovable_spills_have_zero_payload_and_are_not_acknowledged` is `cfg(target_os = "macos")` |

The Linux run also used `--all-features` (enables `s1-overlap-diag`); the
macOS sweep used default features.

## Limits of this evidence

- **Network isolation is shown by the container inspect only** (`Networks`
  holds just `none`, with no address). The run's in-container probe does not
  support the stronger claim made in the task's report: it printed `0` for
  the address count with `ip` errors discarded, and the outbound test used
  `/dev/tcp` under `sh`, which fails with or without a network. All cargo
  commands ran with `--locked --offline`.
- The image was built with `--build-arg BASE_IMAGE=rust:1.90-bookworm`, a
  floating tag, not the Dockerfile's default `rust:1.90.0-bookworm`. The
  toolchain log confirms 1.90.0, and the resolved image ID is recorded above.
- The filesystem was the container's overlay2 layer on a VM disk. Nothing
  here exercises ext4/XFS semantics, real flush behavior, or quotas.
- `HostConfig.NetworkMode` reads `bridge` because that field records the
  creation-time mode; the container was switched to `none` before the runner
  started.

## What is committed

The originals stay uncommitted in the `task_linuxpre` worktree and the
pipeline run directory. [`RAW-SHA256SUMS.txt`](RAW-SHA256SUMS.txt) records
their SHA-256 and size so these extracts can be checked against them.

- Verbatim: all eight `.exit` files, `runner.out`, `toolchain.log`,
  `clippy.log`, `permission-root.log`, `permission-nonroot.log`. `fmt.log` is
  empty and is omitted.
- Bounded extracts: `parallel-root.summary.txt`,
  `parallel-nonroot.summary.txt`, `fd-repeat.summary.txt` keep every cargo
  `Running` / `Finished` line, every `running N tests` line and every
  `test result` line. Per-test lines, fixture diagnostics and `Compiling`
  lines are dropped. Each file's header carries the recount from the original.
- `container.reduced.json`: identity, image, user, command, environment,
  mounts and network fields from `docker inspect`. Daemon paths, network and
  endpoint IDs, the PID and unrelated host-config defaults are dropped.

No file contains a host path, user name, hostname, token or key.

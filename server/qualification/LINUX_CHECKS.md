# Disposable Linux tooling and parallel test checks

This is Studio/container pre-flight evidence, not native-storage, power-loss,
performance, deployment or Q1/Q2 approval. The Gate 11 baseline and open
integrity defects are documented in `docs/PACK_STORAGE.md`.

Build tooling once (network required for Rust components). Production
`Dockerfile` and runtime images are not changed:

```sh
docker build -f qualification/Dockerfile.linux-checks \
  -t ssync-linux-checks .
# Optional: --build-arg BASE_IMAGE=<pinned local Rust 1.90 builder>
```

Use a disposable container and a source archive of the exact committed SHA;
never mount a real data directory or writable host checkout. For example:

```sh
git archive --format=tar HEAD > /tmp/ssync-check-source.tar
docker create --name ssync-linux-check --pull=never ssync-linux-checks sleep infinity
docker cp /tmp/ssync-check-source.tar ssync-linux-check:/tmp/source.tar
docker start ssync-linux-check
docker exec ssync-linux-check sh -c 'tar -xf /tmp/source.tar -C /work; cargo fetch --locked'
docker network disconnect bridge ssync-linux-check
docker network connect none ssync-linux-check
docker exec ssync-linux-check bash qualification/linux-checks.sh /evidence
# Collect even when the runner exits nonzero:
docker cp ssync-linux-check:/evidence ./linux-check-evidence
docker inspect ssync-linux-check > ./linux-check-container.json
docker rm -f ssync-linux-check
```

Choose unique container/archive names on a shared host. Record the source SHA,
archive digest, resolved image ID, Rust versions, architecture and exit codes.
The runner continues after a failed check and returns nonzero if any check
fails; each command has its own `.log` and `.exit`. It executes workspace
clippy with `-D warnings` and locked/offline all-feature workspace tests with
**default parallelism**, both as root and as uid/gid 10001. No serial-suite
substitute is accepted. The inventory group is additionally repeated 20 times
with 16 threads; its FD watermark fixture re-execs itself with an exact filter
so unrelated inventories cannot inflate process-global descriptor counters.

The mode-0555 checkpoint test explicitly prints `SKIP` under root, which may
bypass DAC. Rust's test harness reports an early-return test as `ok`, not
`ignored`: do not count that root result as permission-denial coverage. The
separate non-root invocation must run the denial and unchanged-slot assertions;
its log must have no `SKIP`. The test does not silently skip permission failure
under non-root (for example on a filesystem that ignores mode bits).

## Gate 11 baseline

The joined SHA `5841aeb` includes the final packfile test formatting fix.
Independent Gate 11 passed fmt and clippy, but the runner exited 1 because
both parallel suites hit a data-directory lock in the disk config fixture.
Neither formatting drift nor a lock error is an allowed failure. See
`docs/PHASE3_SERVER_STATUS.md` for the distinct integrity and operational gates.

Linux Darwin-FFI dead-code warnings are fixed by compiling that FFI module only
on Apple targets; portable ACL policy tests still run on Linux. No global
warning suppression or frozen-contract changes are made.

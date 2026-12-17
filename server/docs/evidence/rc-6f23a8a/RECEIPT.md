# Release Candidate Image Receipt: `ssync-server` (`6f23a8a`)

2026-12-13. Image built from the tracked, digest-pinned `Dockerfile` at `6f23a8a06110e3611b63af19db86acf80fbe839b`, unmodified, on the Studio host (linux/amd64 via emulation on arm64). No container was started, no port published, no registry push, no NAS or volume tests, no deployment, nothing on `main`. The earlier archives and images (`rc-c16801cb-canonical`/`94a23f1d`, `rc-c16801cb-integrated-44b2cf92`/`9304e19b`) were re-hashed and left untouched.

This candidate supersedes `rc-c16801cb-integrated-44b2cf92`: it adds the storage fixes in `4d38f26` (reclaim reservation stays gapless past a rowless empty segment, S4 re-gate) and `6f23a8a` (refuse an untracked target segment before reserving; validate rowless segments first) on top of the same integrated lineage, and the RC config preflight is re-pinned to this exact image.

## Sources
| Item | Value |
|---|---|
| Commit | `6f23a8a06110e3611b63af19db86acf80fbe839b` |
| Tree (`git archive` input) | `e882d48ee95231ee055450a8d04ca6a5bb522cc5` |
| `Dockerfile` SHA-256 | `0b75b80bbb9594e83618bab9618219265859e808ccfef5c2d0f61e177b8957a4` (unchanged from `44b2cf92`) |
| `Cargo.lock` SHA-256 | `3d5c3861ebc87017b9ef09e63680ea07329c8494a2cec15ff54cd3537ea46a14` (unchanged) |
| Bases | `rust:1.90-bookworm@sha256:3914072c...e7d8e58f`, `debian:bookworm-slim@sha256:e67eeead...49ce0e` (full digests in the tracked Dockerfile) |
| Built at | `2026-12-12T21:32:37Z` (matches the engine's `Created` field) |

## Image
- Tag (new, distinct): `ssync-server:rc-6f23a8a`
- Config ID: `sha256:6c94576bc8bbc2c3925b878e1e29e983026bda4ebbeaaa785f51975e2d554c64`, `linux/amd64`, 97549186 bytes
- Private archive (`docker save`, mode 0600, outside repo): `image.tar` SHA-256 `7f5866f3c5a912279848ac329c1fe9f411355b51c543168568a8abb24ab3d06c`, 101108224 bytes
- Source archive: `source.tar` SHA-256 `ce5e0cede73e72b0c4bc42a9259450cb5633e373116c7ddbee74f1e333c2c121`, byte-identical to `git archive 6f23a8a` re-run from the clone; the tracked `Dockerfile` inside it hashes to the value above
- Layer diff_ids: layers 1 and 2 are identical to the `44b2cf92` image (`60622903...`, `c74404e7...`); layer 3 (server binary) is new: `sha256:7b12c599bd5adad2b29a7bda78be525e8a8076e53c1ef18ce345d549bf09433b`

## Comparison against retained `9304e19b` archive (`rc-c16801cb-integrated-44b2cf92`, config `cda174fe...`)
The retained archive was re-hashed first: SHA-256 `9304e19bfda471e7f2150cb15f3f36d2eb683dee5512df1519aea4cb704f7512` (matches its `DIGEST.txt`).

| | retained `9304e19b` | new `7f5866f3` |
|---|---|---|
| `/usr/local/bin/ssync-server` SHA-256 | `e6379d2c9a5c5770342b67df8782bb0de143ee48aaf48626d48f77fa6ce97ad6` | `dfdd7ef1a3e3413151d9200d0707adfe2abe015a21c4753fa05f43703217ad6c` |
| size / mode | 8240008 / 0755 root | 8240328 / 0755 root |
| ELF | x86-64 pie, unstripped | x86-64 pie, unstripped |
| layer 1 (debian base), layer 2 (apt/user/data) | `60622903...`, `c74404e7...` | identical |
| `/usr/bin/curl` SHA-256 | `27125f03...` | identical |
| `/etc/ssl/certs/ca-certificates.crt` | `e9c7b63e...`, 222073 bytes | identical |

Image config is identical in every field (User, Env, ExposedPorts, Entrypoint, StopSignal, Healthcheck) and the build history commands match; the only layer that differs is the server binary layer, carrying the two storage fixes above.

## Static verification (archive extraction and local image metadata only; python tar/ELF parsing)
- Local engine `docker image inspect ssync-server:rc-6f23a8a`: Id `sha256:6c94576b...`, RepoTags `[ssync-server:rc-6f23a8a]`, `linux/amd64` — the exact image in the archive (the archived OCI config blob hashes to the same `6c94576b...` ID)
- `User` `10001:10001`; `ssync:x:10001:10001::/home/ssync:/bin/sh`; group `ssync:x:10001:`; `/data` `0755` uid/gid 10001
- Env `SSYNC_DATA_DIR=/data`, `SSYNC_LISTEN=0.0.0.0:8787`; Expose `8787/tcp`; Entrypoint `["/usr/local/bin/ssync-server"]`; StopSignal `SIGTERM`
- Healthcheck: `CMD-SHELL curl --fail --silent http://127.0.0.1:8787/v1/health > /dev/null || exit 1`, interval 30s, timeout 5s, start-period 30m, retries 3 (same as the Dockerfile and the retained image)
- CA: 222073 bytes, 148 `BEGIN CERTIFICATE` blocks (bytes identical to the retained image)

## Config-only preflight for future use

Unchanged from the `44b2cf92` receipt except for the pinned values: the tracked `deploy/compose.yaml` keeps production defaults, and the tracked `deploy/compose.rc.yaml` override requires an explicit `SSYNC_IMAGE`, strips `build` via `!reset null`, and sets `pull_policy: never`, so Compose can only select the inspected local tag.

On the intended host, explicitly export `SSYNC_IMAGE=ssync-server:rc-6f23a8a` in the same environment used to render Compose. Set the remaining Compose variables to the intended existing paths and authorized host IP. Render the effective configuration with:

```
docker compose -f deploy/compose.yaml -f deploy/compose.rc.yaml config --format json
```

and capture `docker image inspect "$SSYNC_IMAGE"` as a separate JSON file; these are configuration/metadata operations, not a deployment. Avoid putting secrets in these snapshots. Then run:

```
python3 deploy/rc-config-preflight.py --archive /path/to/image.tar --compose-json /path/to/compose.json --image-inspect-json /path/to/inspect.json --authorized-ip AUTHORIZED_HOST_IP
```

The checker is pinned to this candidate only — archive SHA-256 `7f5866f3...`, config ID `sha256:6c94576b...`, tag `ssync-server:rc-6f23a8a` — and rejects anything else, including the previous candidate's tag `ssync-server:rc-c16801cb-integrated-44b2cf92`, its config ID `sha256:cda174fe...`, and its archive `9304e19b...`. It hashes the archive, matches the image ID and tag, rejects any `build` section, requires `pull_policy: never`, and checks the rendered image, bind, existing data/token paths, token mount read-only flag, and stop settings without opening the token file or invoking Docker. It relies on trusted, fresh snapshots and the operator's authorized IP; it does not prove the snapshots describe the current engine or that configuration will remain unchanged. Recheck at point of use. It does not authorize deployment or validate runtime behavior. Offline tests: `python3 deploy/test-rc-config-preflight.py`.

Checked against the actual output of `docker compose -f deploy/compose.yaml -f deploy/compose.rc.yaml config --format json` (Compose v5.7.0) with synthetic environment values and temporary paths, the actual `docker image inspect` metadata for `ssync-server:rc-6f23a8a`, and the actual `7f5866f3` archive (no container started, no real tokens). The checker expects that rendering: no `build` section, `pull_policy: never`, the implicit `<project>_default` network only, `command: null`, the entrypoint with each `$` printed as `$$`, and `bind: {"create_host_path": false}` on both mounts. That Compose version omits a false `read_only` but prints `bind: {}` when host-path creation is enabled, so a missing `create_host_path` is rejected. Verified negative controls against the actual archive, inspect metadata, and Compose rendering include: wrong archive (the retained `9304e19b`), wrong inspect metadata (`rc-c16801cb-integrated-44b2cf92` config `cda174fe...` and `rc-c16801cb-canonical`), stale `SSYNC_IMAGE` selections of both earlier tags, rendering `deploy/compose.yaml` without `deploy/compose.rc.yaml`, re-introducing `build`, changing `pull_policy` (`missing`/`always`/`build`/unset), unset/wrong `SSYNC_IMAGE` tags, altered `stop_grace_period`/`stop_signal`, missing/writable/extra mounts, and `create_host_path: true` (with zero missing host paths created). A Compose version that renders these differently fails the check rather than passing it. The test file renders the tracked Compose files through `docker compose config` when Docker is installed (no engine contact, nothing started) and skips that case otherwise.

## Residual gaps
1. Runtime behavior (startup, `/v1/health`, HEALTHCHECK execution) is not exercised, by instruction.
2. `apt-get` is unpinned; the archive hash identifies the exact result.
3. Build ran under amd64 emulation on an arm64 host; cross-host binary reproducibility is not shown.
4. Not pushed to a registry, not signed; distribution is the private archive only.

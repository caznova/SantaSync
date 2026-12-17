# Integrated Release Image Receipt: `ssync-server` (`44b2cf92`)

2026-12-13. Image built from the tracked, digest-pinned `Dockerfile` at `44b2cf92de64d25adae3ef6b1033e5b7fe542e02` (tip of `release/rc-c16801cb-integrated`), unmodified. Built on the Studio host (linux/amd64 via emulation on arm64). No container was started, no port published, no registry push, no NAS or volume tests, no deployment, nothing on `main`. The earlier image `ssync-server:rc-c16801cb-canonical` and its archive were not touched.

## Sources
| Item | Value |
|---|---|
| Commit | `44b2cf92de64d25adae3ef6b1033e5b7fe542e02` |
| Tree (`git archive` input) | `0c1e2c8acf0d497bb784112ffbdddf41254c150f` |
| `Dockerfile` SHA-256 | `0b75b80bbb9594e83618bab9618219265859e808ccfef5c2d0f61e177b8957a4` |
| `Cargo.lock` SHA-256 | `3d5c3861ebc87017b9ef09e63680ea07329c8494a2cec15ff54cd3537ea46a14` (same as the `c16801cb` canonical receipt) |
| Build | `docker buildx build --platform linux/amd64 --provenance=false --load`; `cargo build --locked --release -p ssync-server` in the build stage (1m11s) |
| Bases | `rust:1.90-bookworm@sha256:3914072c...e7d8e58f`, `debian:bookworm-slim@sha256:e67eeead...49ce0e` (full digests in the tracked Dockerfile) |

## Image
- Tag (new, distinct): `ssync-server:rc-c16801cb-integrated-44b2cf92`
- Config ID: `sha256:cda174fec1a44fa943849097e81d43f8e130d4ec7231d74d9526a303af5890e0`, `linux/amd64`, 97548866 bytes
- Private archive (`docker save`, mode 0400, outside repo): `image.tar` SHA-256 `9304e19bfda471e7f2150cb15f3f36d2eb683dee5512df1519aea4cb704f7512`, 101107712 bytes
- Layer diff_ids: layers 1 and 2 are identical to the retained image; layer 3 (server binary) is new: `sha256:f95f10b25fd7ddeda9ed36f870b5e8988d10201b49b8764bed059fe5f962e42b` (8243200 bytes).

## Comparison against retained `94a23f1d` archive (`rc-c16801cb-canonical`, config `f3968814...`)
The retained archive was re-hashed first: SHA-256 `94a23f1d9376bd162d13de23406388d6829de38e579c111c687a985f1d36eb4c` (matches).

| | retained `94a23f1d` | new `9304e19b` |
|---|---|---|
| `/usr/local/bin/ssync-server` SHA-256 | `f1037177745783c68a86311d751141788c67e5d8d11d9fb357b5f8f1f59f7ce2` | `e6379d2c9a5c5770342b67df8782bb0de143ee48aaf48626d48f77fa6ce97ad6` |
| size / mode | 8240072 / 0755 root | 8240008 / 0755 root |
| ELF | x86-64, unstripped | x86-64, unstripped |
| layer 1 (debian base), layer 2 (apt/user/data) | `60622903...`, `c74404e7...` | identical |
| `/usr/bin/curl` SHA-256 | `27125f03...e29c` | identical |

Image config is identical in every field (User, Env, ExposedPorts, Entrypoint, StopSignal, Healthcheck) and build history commands match. The only layer that differs is the server binary layer; no file path exists in one image and not the other. apt content matched the earlier build (same curl and CA bytes), but apt is unpinned, so that is an observation, not a guarantee.

## Static verification (archive extraction only, python tar/ELF parsing)
- `User` `10001:10001`; `ssync:x:10001:10001::/home/ssync:/bin/sh`; group `ssync:x:10001:`; `/data` `0755` uid/gid 10001
- Env `SSYNC_DATA_DIR=/data`, `SSYNC_LISTEN=0.0.0.0:8787`; Expose `8787/tcp`; Entrypoint `["/usr/local/bin/ssync-server"]`; StopSignal `SIGTERM`
- Healthcheck: `CMD-SHELL curl --fail --silent http://127.0.0.1:8787/v1/health > /dev/null || exit 1`, interval 30s, timeout 5s, start-period 30m, retries 3 (same as the Dockerfile and the retained image)
- CA: `/etc/ssl/certs/ca-certificates.crt` `0644`, 222073 bytes, SHA-256 `e9c7b63ee2623386e9b0a3ee32f499d01a8ea23dc83b8383ddff9f8e749543b7`, 148 `BEGIN CERTIFICATE` blocks, 148 `/etc/ssl/certs/*.pem` links, 148 `/usr/share/ca-certificates/**/*.crt` (all identical to the retained image)

## Config-only preflight for future use

The tracked `deploy/compose.yaml` preserves production defaults (`image: ${SSYNC_IMAGE:-ssync-server:local}`, `build: context: ..`, and Compose's default pull policy). Do not use `deploy/compose.yaml` alone for the RC, because it could fall back to the default tag or select a rebuild/pull instead of the inspected tag. Instead, layer the tracked RC override `deploy/compose.rc.yaml`, which requires an explicit `SSYNC_IMAGE`, strips `build` via `!reset null`, and sets `pull_policy: never`.

On the intended host, explicitly export `SSYNC_IMAGE=ssync-server:rc-c16801cb-integrated-44b2cf92` in the same environment used to render Compose. Set the remaining Compose variables to the intended existing paths and authorized host IP. Render the effective configuration with:

```
docker compose -f deploy/compose.yaml -f deploy/compose.rc.yaml config --format json
```

and capture `docker image inspect "$SSYNC_IMAGE"` as a separate JSON file; these are configuration/metadata operations, not a deployment. Avoid putting secrets in these snapshots. Then run:

```
python3 deploy/rc-config-preflight.py --archive /path/to/image.tar --compose-json /path/to/compose.json --image-inspect-json /path/to/inspect.json --authorized-ip AUTHORIZED_HOST_IP
```

The checker hashes the archive, matches the image ID and tag, rejects any `build` section, requires `pull_policy: never`, and checks the rendered image, bind, existing data/token paths, token mount read-only flag, and stop settings without opening the token file or invoking Docker. It relies on trusted, fresh snapshots and the operator's authorized IP; it does not prove the snapshots describe the current engine or that configuration will remain unchanged. Recheck at point of use. It does not authorize deployment or validate runtime behavior. Offline tests: `python3 deploy/test-rc-config-preflight.py`.

Checked against the actual output of `docker compose -f deploy/compose.yaml -f deploy/compose.rc.yaml config --format json` (Compose v5.7.0) with synthetic environment values and temporary paths, the actual `docker image inspect` metadata for `ssync-server:rc-c16801cb-integrated-44b2cf92`, and the actual `9304e19b` archive (no container started, no real tokens). The checker expects that rendering: no `build` section, `pull_policy: never`, the implicit `<project>_default` network only, `command: null`, the entrypoint with each `$` printed as `$$`, and `bind: {"create_host_path": false}` on both mounts. That Compose version omits a false `read_only` but prints `bind: {}` when host-path creation is enabled, so a missing `create_host_path` is rejected. Verified negative controls against the actual archive, inspect metadata, and Compose rendering include: wrong archive (`94a23f1d`), wrong inspect metadata (`rc-c16801cb-canonical`), rendering `deploy/compose.yaml` without `deploy/compose.rc.yaml`, re-introducing `build`, changing `pull_policy` (`missing`/`always`/`build`/unset), unset/wrong `SSYNC_IMAGE` tags, altered `stop_grace_period`/`stop_signal`, missing/writable/extra mounts, and `create_host_path: true` (with zero missing host paths created). A Compose version that renders these differently fails the check rather than passing it. The test file renders the tracked Compose files through `docker compose config` when Docker is installed (no engine contact, nothing started) and skips that case otherwise.

## Residual gaps
1. Runtime behavior (startup, `/v1/health`, HEALTHCHECK execution) is not exercised, by instruction.
2. `apt-get` is unpinned; the archive hash identifies the exact result.
3. Build ran under amd64 emulation on an arm64 host; cross-host binary reproducibility is not shown.
4. Not pushed to a registry, not signed; distribution is the private archive only.

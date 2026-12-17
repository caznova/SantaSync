# Canonical Release Image Receipt: `ssync-server` (`c16801cb`)

2026-12-13. Separate canonical image built from the unmodified repo `Dockerfile` (identical at `c16801cb` and `3a94dfc`), changed only by digest-pinning the two `FROM` lines. Supersedes the offline-divergent recipe in `rc-c16801cb-560c3074-image-tmxkp1mwo` (3007301f), which is left untouched. No container was started, no port published, no push, signing, deployment, NAS/Studio access. Tag `ssync-server:rc-c16801cb-canonical` is new; no existing image or archive was overwritten.

## Sources
| Item | Value |
|---|---|
| Commit | `c16801cb1ab8ed012fad3513c9335783f24ee501` |
| Tree (`git archive` input) | `549a525a1c106c24a1549b773d6a55208321aae3` |
| `Cargo.lock` SHA-256 | `3d5c3861ebc87017b9ef09e63680ea07329c8494a2cec15ff54cd3537ea46a14` (same as 3007301f receipt) |
| Build | `cargo build --locked --release -p ssync-server` inside the build stage (cargo finished in 1m12s) |

## Pinned bases (Docker Official Images, docker.io/library, resolved from registry; multi-arch index digests)
- `rust:1.90-bookworm@sha256:3914072ca0c3b8aad871db9169a651ccfce30cf58303e5d6f2db16d1d8a7e58f`
- `debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e`

Built with `docker buildx build --platform linux/amd64 --provenance=false --load` (arm64 host, amd64 via emulation).

## Image
- Config ID: `sha256:f3968814125b43f27f6974d08af2590d644116a635f86d28f05141ef07b4d9ae`, `linux/amd64`, 97548930 bytes
- Private archive (`docker save`, kept outside repo): `image.tar` SHA-256 `94a23f1d9376bd162d13de23406388d6829de38e579c111c687a985f1d36eb4c`
- Layers (3/3 SHA-256 of blob == `rootfs.diff_ids`):
  1. `sha256:606229031e76a82c486df00d2565c45a89bb848a4df0fb315d9c4c47b3682530` (77946880; same debian base layer as the earlier image)
  2. `sha256:c74404e78650c06d28357319d5370f16fffa24db8d712619f977195324c35498` (14899712; curl, ca-certificates, ssync user, /data)
  3. `sha256:4543b4d238c78f0dd4cb95538828663c0343be490ad28632e430836fe1a0ff6e` (8243200; server binary)

## Offline verification (archive extraction only, python tar/ELF parsing)
- `User` `10001:10001`; `/etc/passwd` `ssync:x:10001:10001::/home/ssync:/bin/sh`; `/etc/group` `ssync:x:10001:`
- `/data` dir `0755` uid/gid 10001
- Env `SSYNC_DATA_DIR=/data`, `SSYNC_LISTEN=0.0.0.0:8787`; Expose `8787/tcp`; Entrypoint `["/usr/local/bin/ssync-server"]`; StopSignal `SIGTERM`
- Healthcheck preserved: `CMD-SHELL curl --fail --silent http://127.0.0.1:8787/v1/health > /dev/null || exit 1`, interval 30s, timeout 5s, start-period 30m, retries 3
- `/usr/local/bin/ssync-server`: `0755` root, 8240072 bytes, SHA-256 `f1037177745783c68a86311d751141788c67e5d8d11d9fb357b5f8f1f59f7ce2` (unstripped, built in-image; differs from the earlier 8240368-byte binary, which was built elsewhere)
- `/usr/bin/curl`: `0755`, 280800 bytes, SHA-256 `27125f0331490b7fbf4da11f2bd913ce1b94e071367b2fa8e535ce8c5526e29c`
- CA: `/etc/ssl/certs/ca-certificates.crt` present, `0644`, 222073 bytes, SHA-256 `e9c7b63ee2623386e9b0a3ee32f499d01a8ea23dc83b8383ddff9f8e749543b7`; 148 `/etc/ssl/certs/*.pem` links and 148 `/usr/share/ca-certificates/**/*.crt`
- DT_NEEDED closure of `ssync-server`, `curl` and `/bin/sh` (dash): 37 ELF objects resolved, 0 missing. Server needs `libgcc_s.so.1`, `libm.so.6`, `libc.so.6`, `ld-linux-x86-64.so.2`; curl pulls `libcurl.so.4` and its transitive libs from apt.

## Residual gaps
1. Runtime behavior (startup, `/v1/health`, HEALTHCHECK execution) is not exercised, by instruction.
2. `apt-get` is unpinned: curl/ca-certificates/transitive package versions reflect the Debian mirror at build time (not a snapshot). The base digests and Cargo.lock are pinned; apt content is not. The archive hash identifies the exact result.
3. Build ran under amd64 emulation on an arm64 host; the binary hash is not shown to be reproducible across hosts.
4. Not pushed to a registry, not signed; distribution is the private archive only.

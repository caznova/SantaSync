# Release Packaging Receipt: `ssync-server` (`c16801cb`)

2026-12-13. Sanitized offline release-packaging verification and archive retention receipt for `ssync-server:rc-c16801cb-local`. No container was started; no credentials, registry push, NAS/Studio access, or deployment was performed.

## Source & Artifact Provenance

| Item | Value |
|---|---|
| Server commit | `c16801cb1ab8ed012fad3513c9335783f24ee501` (`review/f2-abort-tmxkhh9l0`) |
| Server tree | `549a525a1c106c24a1549b773d6a55208321aae3` |
| `Cargo.lock` SHA-256 | `3d5c3861ebc87017b9ef09e63680ea07329c8494a2cec15ff54cd3537ea46a14` |
| Paired client context | `560c30745e0177595371077855c1875b187d83f8` |
| Unstripped `ssync-server` | `8240368` bytes, SHA-256 `e58193b0dee3351ba434d4f2be0b707751128243ae0aa49b5ee640e4a5e41666`, BuildID `02ec371439b4a28b571b2982e2f7372d9c6b3deb` |
| Stripped `ssync-server` | `6317952` bytes, SHA-256 `345d90bad83207e94dabaad3db621dd71bc09234c3866f4c8dfa4273782646bd` |

## Image Identity & Portable Archive

- **Local image tag**: `ssync-server:rc-c16801cb-local`
- **Image config ID**: `sha256:dc2404995ca62a3108e291e4d16e085e102cadfbae851387ee9d6d5395b53132`
- **Platform**: `linux/amd64`
- **Reported image size**: `98103549` bytes
- **Private portable archive**: `ssync-server-rc-c16801cb-local.tar` (`101235200` bytes, SHA-256 `ce91820b9f179c412199b654c1fbfe2fcb5c9ade3c5091be6c890a096b621ba1`)
- **Layers verified against `rootfs.diff_ids` (4/4 matched)**:
  1. `sha256:606229031e76a82c486df00d2565c45a89bb848a4df0fb315d9c4c47b3682530` (`77946880` bytes)
  2. `sha256:2d45981d11e06b30a27c64bc914f88924bf139c63c125b61879cd9f28a07038a` (`16384` bytes)
  3. `sha256:75fbb02c25dd1673d0e949a03bdf0ba1b214c5af65b9125a2d6e55813baff1e4` (`6321152` bytes)
  4. `sha256:746535f629d3e8e818a97d924a993eeaccccb349fe16e19629435830fad27c54` (`16931328` bytes)

## Offline Image Inspection Results

Inspected directly from the exported `docker save` archive layers and config JSON without starting any container:

### 1. Image Config & Rootfs Metadata

- `User`: `10001:10001` (verified `ssync:x:10001:10001::/home/ssync:/usr/sbin/nologin` in `/etc/passwd` and `ssync:x:10001:` in `/etc/group`)
- `/data`: directory, mode `0o755`, `uid=10001`, `gid=10001`
- `Env`: `PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`, `SSYNC_DATA_DIR=/data`, `SSYNC_LISTEN=0.0.0.0:8787`
- `ExposedPorts`: `8787/tcp`
- `Entrypoint`: `["/usr/local/bin/ssync-server"]`
- `StopSignal`: `SIGTERM`
- `Healthcheck`: `CMD-SHELL`, `LD_LIBRARY_PATH=/opt/hc/lib /opt/hc/curl --fail --silent http://127.0.0.1:8787/v1/health > /dev/null || exit 1` (`Interval=30s`, `Timeout=5s`, `StartPeriod=30m`, `Retries=3`)

### 2. Server Artifact ELF & Library Closure

- Path in image: `/usr/local/bin/ssync-server` (`mode=0o755`, `uid=0`, `gid=0`, `6317952` bytes)
- SHA-256 inside image: `345d90bad83207e94dabaad3db621dd71bc09234c3866f4c8dfa4273782646bd` (bit-identical to `rep/stripped`)
- ELF64 `x86-64` (`e_machine=62`), `PT_INTERP=/lib64/ld-linux-x86-64.so.2` (resolved in image to `/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2`), no `RPATH`/`RUNPATH`
- `DT_NEEDED` (`4/4` resolved, `0` missing): `libgcc_s.so.1`, `libm.so.6`, `libc.so.6`, `ld-linux-x86-64.so.2`
- Max `GLIBC_*` symbol version required: `GLIBC_2.35` (image `/usr/lib/x86_64-linux-gnu/libc.so.6` provides up to `GLIBC_2.36`)

### 3. Static Healthcheck Binary & Library Closure

- `/opt/hc/curl`: `mode=0o755`, `uid=0`, `gid=0`, `280800` bytes, SHA-256 `58824afa640f512e07e895c0f2d1e1fe2c3fd1456acab689b6e4c1c75cef2593`, ELF64 `x86-64`, `PT_INTERP=/lib64/ld-linux-x86-64.so.2`, no `RPATH`/`RUNPATH`
- Direct `DT_NEEDED`: `libcurl.so.4`, `libz.so.1`, `libc.so.6`
- Transitive closure with `LD_LIBRARY_PATH=/opt/hc/lib`: **32/32 libraries resolved (0 missing)**
  - `29` shared libraries bundled in `/opt/hc/lib/` (`mode=0o644`): `libbrotlicommon.so.1`, `libbrotlidec.so.1`, `libcom_err.so.2`, `libcrypto.so.3`, `libcurl.so.4`, `libffi.so.8`, `libgmp.so.10`, `libgnutls.so.30`, `libgssapi_krb5.so.2`, `libhogweed.so.6`, `libidn2.so.0`, `libk5crypto.so.3`, `libkeyutils.so.1`, `libkrb5.so.3`, `libkrb5support.so.0`, `liblber-2.5.so.0`, `libldap-2.5.so.0`, `libnettle.so.8`, `libnghttp2.so.14`, `libp11-kit.so.0`, `libpsl.so.5`, `librtmp.so.1`, `libsasl2.so.2`, `libssh2.so.1`, `libssl.so.3`, `libtasn1.so.6`, `libunistring.so.2`, `libz.so.1`, `libzstd.so.1`
  - `3` system libraries resolved in `/lib/x86_64-linux-gnu/`: `libc.so.6`, `libresolv.so.2`, `ld-linux-x86-64.so.2`
- `/bin/sh` (required by `CMD-SHELL` healthcheck): resolves to `/usr/bin/dash` (`mode=0o755`, `125640` bytes), `2/2` libraries resolved (`libc.so.6`, `ld-linux-x86-64.so.2`, `0` missing)
- Max `GLIBC_*` symbol version required across `/opt/hc/curl` and `/bin/sh` closures: `GLIBC_2.35` <= image `GLIBC_2.36`

## Identified Package Blockers / Residual Gaps

1. **Unpinned base images (`RepoDigests` empty)**: `rust:1.90-bookworm` (`sha256:cc39c88a...`) and `debian:bookworm-slim` (`sha256:b1cc73e6...`) are local tag-only cache images with no registry digest.
2. **Recipe divergence from repo `Dockerfile`**: This offline build (`--pull=false --network none`) strips the pre-built `ssync-server` binary and bundles `curl` + 29 `.so` libraries from `rust:1.90-bookworm` into `/opt/hc` rather than running `cargo build` from source and `apt-get install curl ca-certificates` in `debian:bookworm-slim`.
3. **Missing `ca-certificates` in runtime image**: `/etc/ssl/certs/*.crt` is not present (`False`). The plain HTTP healthcheck (`http://127.0.0.1:8787/v1/health`) does not require CA certificates, but outbound TLS connections from inside the container would lack system CAs.
4. **No runtime execution verification**: No container was started; server startup, `/v1/health` HTTP response, `HEALTHCHECK` execution, and `deploy/compose.yaml` integration (`SSYNC_RUN=container`, `/run/secrets/ssync-tokens`) remain unexercised at runtime.
5. **Local-only distribution**: The image is not pushed to a container registry; distribution relies on the retained private `.tar` archive.

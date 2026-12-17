#!/usr/bin/env bash
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
unset LIBSQLITE3_SYS_USE_PKG_CONFIG OPENSSL_DIR OPENSSL_LIB_DIR OPENSSL_INCLUDE_DIR \
    OPENSSL_STATIC OPENSSL_NO_VENDOR SQLCIPHER_LIB_DIR SQLCIPHER_INCLUDE_DIR SDKROOT
export LIBSQLITE3_FLAGS="-DSQLCIPHER_OMIT_LOG -DSQLCIPHER_OMIT_LOG_DEVICE"
export CARGO_PROFILE_RELEASE_PANIC=unwind
export IPHONEOS_DEPLOYMENT_TARGET=17.0
export MACOSX_DEPLOYMENT_TARGET=15.0

cd "$(dirname "$0")/../.."
root=$PWD
build="$root/ios/build"
sources="$root/ios/SsyncIOSKit/Sources/SsyncBindings/Generated"
target_dir="${SSYNC_IOS_TARGET_DIR:-${CARGO_TARGET_DIR:-$root/target/ios-binding}}"
mode=full
print_only=false
for arg do
    case "$arg" in
        --sim-only) mode=sim-only ;;
        --print-fingerprint) print_only=true ;;
        *) echo "usage: $0 [--sim-only] [--print-fingerprint]" >&2; exit 2 ;;
    esac
done
fingerprint() {
    python3 - "$mode" <<'PY'
import hashlib, os, sys
from pathlib import Path
h = hashlib.sha256()
paths = list(map(Path, ['ios/native/Cargo.toml', 'ios/native/Cargo.lock',
    'ios/native/bindgen.toml', 'ios/scripts/build-ios-libs.sh', 'Cargo.toml', 'Cargo.lock']))
for directory in ('ios/native/src', 'crates/ssync-core', 'crates/ssync-ffi',
                  'crates/ssync-net', 'crates/ssync-format'):
    paths.extend(p for p in Path(directory).rglob('*') if p.is_file())
for p in sorted(paths):
    h.update(os.fsencode(p) + b'\0' + hashlib.sha256(p.read_bytes()).digest())
h.update(sys.argv[1].encode() + b'\0' + os.environ['LIBSQLITE3_FLAGS'].encode())
print(h.hexdigest())
PY
}
input=$(fingerprint)
if $print_only; then echo "$input"; exit 0; fi
mkdir -p "$build" "$target_dir"
target_dir=$(cd "$target_dir" && pwd)
stage=$(mktemp -d "$build/stage.XXXXXX")
lock="$build/.publish.lock"
locked=false
new="release.${stage##*.}"
current=.ssync-current
cleanup() {
    # Failure before the generation switch must not leave an unpublished release.
    if $locked && [[ $(readlink "$build/$current" || true) != "$new" ]]; then
        rm -rf "$build/$new"
    fi
    rm -rf "$stage"
    if $locked; then rmdir "$lock"; fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
release="$stage/release"
headers="$stage/Headers"
gen="$release/Generated"
mkdir -p "$headers" "$gen"
args=()
targets=(aarch64-apple-ios-sim aarch64-apple-darwin)
slices=(ios-arm64-simulator macos-arm64)
if [[ $mode == full ]]; then targets+=(aarch64-apple-ios); slices+=(ios-arm64); fi
for i in "${!targets[@]}"; do
    target=${targets[i]}
    cargo build --offline --locked --release --lib --manifest-path ios/native/Cargo.toml \
        --target "$target" --target-dir "$target_dir"
    # Pin the archive used by bindgen and xcodebuild even with a shared Cargo cache.
    archive="$stage/$target/libssync_ios.a"
    mkdir -p "${archive%/*}"
    cp "$target_dir/$target/release/libssync_ios.a" "$archive"
    args+=(-library "$archive" -headers "$headers")
done
cargo run --offline --locked -p ssync-ffi --features bindgen --bin uniffi-bindgen -- \
    generate --library "$stage/${targets[0]}/libssync_ios.a" \
    --config ios/native/bindgen.toml --language swift --no-format --out-dir "$gen"
mv "$gen"/*.h "$headers/"
for map in "$gen"/*.modulemap; do cat "$map"; printf '\n'; done > "$headers/module.modulemap"
rm "$gen"/*.modulemap
xc=SsyncIOSFFI.xcframework
manifest=SsyncIOSFFI.provenance.json
xcodebuild -create-xcframework "${args[@]}" -output "$release/$xc"
for slice in "${slices[@]}"; do
    archive="$release/$xc/$slice/libssync_ios.a"
    member=$(xcrun ar -t "$archive" | awk '/sqlcipher\.o$/ { print }')
    if [[ ! $member || $member == *$'\n'* ]]; then echo "$slice: expected one SQLCipher object" >&2; exit 1; fi
    xcrun ar -p "$archive" "$member" > "$stage/sqlcipher.o"
    xcrun nm -a "$stage/sqlcipher.o" > "$stage/symbols"
    strings -a "$stage/sqlcipher.o" > "$stage/strings"
    if ! grep -q sqlcipher_codec_ctx_init "$stage/symbols" || ! grep -q cipher_version "$stage/strings" ||
        grep -Eq 'sqlcipher_log|os_log' "$stage/symbols" || grep -Eq 'sqlcipher_log|cipher_log_device|%\{public\}s' "$stage/strings"; then
        echo "$slice: SQLCipher implementation or logging control failed" >&2; exit 1
    fi
done
python3 - "$release" "$input" "$mode" "${slices[@]}" > "$release/$manifest" <<'PY'
import hashlib, json, os, sys
from pathlib import Path
base, fingerprint, mode, *slices = sys.argv[1:]
paths = [f'SsyncIOSFFI.xcframework/{s}/libssync_ios.a' for s in slices]
paths += [f'Generated/{s}.swift' for s in ('ssync_ffi', 'ssync_ios')]
def digest(p):
    h = hashlib.sha256()
    with (Path(base) / p).open('rb') as f:
        for block in iter(lambda: f.read(1024*1024), b''): h.update(block)
    return h.hexdigest()
print(json.dumps(dict(input_fingerprint=fingerprint, mode=mode, slices=slices,
    libsqlite3_flags=os.environ['LIBSQLITE3_FLAGS'], sha256={p:digest(p) for p in paths}), indent=2))
PY
[[ $(fingerprint) == "$input" ]] || { echo 'Inputs changed during build' >&2; exit 1; }
for ((i=0; i<60; ++i)); do
    if mkdir "$lock" 2>/dev/null; then locked=true; break; fi
    sleep 1
done
$locked || { echo "Publication busy: $lock" >&2; exit 1; }
# Stable public names all resolve through one atomically replaced generation link.
# Generated stays a real directory (SwiftPM source discovery and gitignore).
old=$(readlink "$build/$current" || true)
link() {
    local path=$1 dest=$2
    [[ $(readlink "$path" || true) == "$dest" ]] && return 0
    ln -s "$dest" "$stage/link"
    if [[ -d $path && ! -L $path ]]; then mv "$path" "$stage/legacy-${path##*/}"; fi
    mv -fh "$stage/link" "$path"
}
mv "$release" "$build/$new"
mkdir -p "$sources"
for name in ssync_ffi.swift ssync_ios.swift; do
    link "$sources/$name" "../../../../build/$current/Generated/$name"
done
link "$build/$xc" "$current/$xc"
link "$build/$manifest" "$current/$manifest"
link "$build/$current" "$new"
if [[ $old =~ ^release\.[[:alnum:]]+$ ]]; then rm -rf "$build/$old"; fi
printf 'Published %s (%s)\n' "$manifest" "$mode"

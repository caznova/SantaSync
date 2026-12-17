#!/usr/bin/env bash
# Generates fresh Swift bindings from a built ssync-ffi library and checks that the
# emitted C header is plain C: no Swift keyword quoting leaks into it, and it
# compiles as C11 with warnings as errors. Both the crate's own uniffi.toml and
# the Apple bindgen.toml override are exercised. Run from the repository root:
#   crates/ssync-ffi/tests/swift_header_c.sh [path/to/libssync_ffi.{dylib,so,a}]
set -euo pipefail
lib=${1:-target/release/libssync_ffi.dylib}
[[ -f $lib ]] || { echo "missing library: $lib" >&2; exit 1; }
cc=${CC:-cc}
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
gen() {
    cargo run --quiet --locked -p ssync-ffi --features bindgen --bin uniffi-bindgen -- \
        generate --library "$lib" --language swift --no-format --out-dir "$1" "${@:2}" >/dev/null
}
check() {
    local dir=$1 h
    h=$(ls "$dir"/ssync_ffiFFI.h)
    if grep -n '`' "$h" | grep -v '^[0-9]*:[[:space:]]*//'; then
        echo "$h: backtick outside a comment" >&2; exit 1
    fi
    grep -q 'UniffiCallbackInterfaceTransferSourcesMethod0 _Nonnull openSource;' "$h" \
        || { echo "$h: TransferSources vtable field not renamed" >&2; exit 1; }
    printf '#include "ssync_ffiFFI.h"\nint main(void) { return (int)sizeof(UniffiVTableCallbackInterfaceTransferSources) == 0; }\n' \
        > "$dir/check.c"
    "$cc" -std=c11 -Wall -Wextra -Werror -Wno-nullability-completeness -I "$dir" -c "$dir/check.c" -o "$dir/check.o"
    if command -v swiftc >/dev/null; then
        swiftc -typecheck -module-name ssync_ffi -I "$dir" \
            -Xcc -fmodule-map-file="$dir/ssync_ffiFFI.modulemap" "$dir/ssync_ffi.swift"
    fi
    echo "ok: $h"
}
gen "$out/crate"
check "$out/crate"
gen "$out/apple" --config ios/native/bindgen.toml
check "$out/apple"

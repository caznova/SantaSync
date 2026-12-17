#!/usr/bin/env bash
# Source the Android toolchain env.sh before running this script.
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
: "${ANDROID_NDK_HOME:?Source the Android toolchain env.sh first}"
app=android/app/src/main
# Keep unwind enabled: UniFFI's generated entry points catch panics and report them to Kotlin.
export CARGO_PROFILE_RELEASE_PANIC=unwind
# The local store is SQLCipher (CLIENT_API.md section 4) with a vendored static OpenSSL. Compile out
# SQLCipher's own logging: on Android it writes to logcat through liblog, which would add a shared
# library dependency beyond libc, libdl and libm, and nothing it could log is needed by the app.
# OMIT_LOG removes the logger; OMIT_LOG_DEVICE also removes the profiling path that calls logcat.
export LIBSQLITE3_FLAGS="-DSQLCIPHER_OMIT_LOG -DSQLCIPHER_OMIT_LOG_DEVICE"
cargo ndk --platform 29 -t arm64-v8a -t x86_64 -o "$app/jniLibs" \
    build --locked --release --lib --manifest-path android/native/Cargo.toml --target-dir "$PWD/target/android-binding"
# An incremental build may still have the old standalone binding. Never package two SQLCiphers.
rm -f "$app"/jniLibs/{arm64-v8a,x86_64}/libssync_ffi.so
# Read the metadata from the actual Android artifact, not a potentially stale host build.
cargo run --locked -p ssync-ffi --features bindgen --bin uniffi-bindgen -- \
    generate "$app/jniLibs/arm64-v8a/libssync_android.so" --config android/native/bindgen.toml --language kotlin --no-format --out-dir "$app/java"

#!/usr/bin/env bash
# Builds what the macOS app links against, into build/:
#   build/OtterSpiceCore.xcframework  libotterspice_core.dylib (install name
#                                     @rpath/libotterspice_core.dylib), C header, module map
#   build/swift/otterspice_core.swift the Swift bindings (add to the app target)
set -euo pipefail
cd "$(dirname "$0")/.."

target=aarch64-apple-darwin
lib=target/$target/release/libotterspice_core.dylib
out=build

# no home paths (sources, cargo registry) in the shipped dylib
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=~"
cargo build --release --target "$target" --lib

rm -rf "$out"
mkdir -p "$out/swift" "$out/headers"
# Library mode: the API is read from the metadata in the built dylib.
cargo run --release --manifest-path tools/uniffi-bindgen/Cargo.toml --target-dir target \
    --bin uniffi-bindgen -- generate --library "$lib" --language swift --out-dir "$out/swift"
mv "$out/swift/otterspice_coreFFI.h" "$out/headers/"
# An xcframework's headers directory carries the module map under this fixed name.
mv "$out/swift/otterspice_coreFFI.modulemap" "$out/headers/module.modulemap"

xcodebuild -create-xcframework -library "$lib" -headers "$out/headers" \
    -output "$out/OtterSpiceCore.xcframework"

otool -L "$out/OtterSpiceCore.xcframework/macos-arm64/libotterspice_core.dylib"

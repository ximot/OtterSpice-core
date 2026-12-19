# OtterSpice core

A SPICE remote console client library written in Rust, used by the OtterSpice macOS app to show virtual machine consoles from [Incus](https://linuxcontainers.org/incus/).

It covers:

- the Incus REST client, with a client certificate and a pinned server certificate;
- the SPICE channels: link, main, display (bitmap and LZ), inputs, cursor and playback (raw PCM);
- the guest agent: clipboard and display resize;
- a session API exported to Swift with [UniFFI](https://github.com/mozilla/uniffi-rs).

## Build

```sh
cargo test
scripts/build-xcframework.sh   # build/OtterSpiceCore.xcframework and Swift bindings (Apple Silicon)
```

## License

LGPL-2.1-or-later, see [LICENSE](LICENSE). Each OtterSpice release ships `libotterspice_core.dylib` built from the matching `vX.Y.Z` tag of this repository. You can rebuild it from source and replace it in the app bundle.

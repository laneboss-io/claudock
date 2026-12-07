# Optional macOS app

The menu bar app lives here as a thin SwiftUI + AppKit shell over the shared Rust
kernel (`crates/claudock-core`), linked statically via `crates/claudock-ffi/swift`
(`ClaudockCore` / `libclaudock_ffi.a`). The `claudock` CLI builds and installs
directly from the Rust workspace on both macOS and Linux without this directory.

To build or test the app directly during development:

```sh
cargo build --release -p claudock-ffi
xcrun swift test --package-path macos
xcrun swift build --package-path macos
```

Set `CLAUDOCK_FFI_LIB_DIR` if `libclaudock_ffi.a` was built into a custom
`CARGO_TARGET_DIR`.

To package the full `.app` bundle (with both `Contents/MacOS/ClaudockApp` and
the Rust `Contents/MacOS/claudock` CLI):

```sh
./scripts/build-app.sh dist/development
```

Choose a fresh output directory for each bundle build. A future WidgetKit widget
will live in this directory and link the same `ClaudockCore` package.

See the [development guide](../CONTRIBUTING.md),
[architecture notes](../docs/ARCHITECTURE.md), and
[release checklist](../docs/RELEASING.md).

# Akort iOS (SwiftUI)

Native SwiftUI mobile command center for Akort, targeting iOS 18+ and consuming the shared Rust client (`crates/akort-mobile-ffi`) via UniFFI (`0.33.0`, Rust `1.100.1`, edition `2024`).

## Layout

- `Project.yml` — XcodeGen project definition (`Akort` app, `AkortMobileFFI` static library target, `AkortUITests`).
- `Package.swift` — SwiftPM manifest for syntax checks and non-simulator builds.
- `Akort/Theme/AkortTokens.swift` — 7-level OLED color ladder, typography, HIG dimensions, 7 agent states + `Reconnecting` overlay badge, and the Pin Block vector mark.
- `Akort/Bridge/AkortBridge.swift` — Swift protocol and `@MainActor` `AkortMobileStore` wrapping `AkortMobileFFI` (`BackendMode`, `RecoveryBatch` revision-ordered projection, `AccountLifecycleStatus`, `FallbackPolicy`, `FailbackPolicy`, offline outbox).
- `Akort/AkortApp.swift` — Entry point and 4-tab root (`Missions · Tree · Needs you · Settings`).
- `Akort/Views/` — Boards `301`–`306` (`MissionsView`, `ThreadView`, `TreeOutlineView`, `InboxView`, `SettingsView`, `AccountsView`).
- `Akort/Localizable.xcstrings` — Localized app string catalog.
- `Akort/Chat.xcstrings` — Localized chat string catalog.
- `Akort/Inbox.xcstrings` — Localized inbox/settings string catalog.
- `AkortUITests/` — `CommandCenterTests.swift`, `RoutingTests.swift`, `ChatTests.swift`, and `InboxAccountsTests.swift`.

## Building the Rust Static Library and Running Xcode

`Project.yml` compiles `crates/akort-mobile-ffi/bindings/swift/AkortMobileFFI.swift` directly through the `AkortMobileFFI` static library target and links `libakort_mobile_ffi.a` from `target/<ios-triple>/{debug,release}`. The Debug configuration searches `target/<ios-triple>/debug` first and then `release`; Release searches `release` only. Build the Rust static library for the simulator or device before running `xcodebuild`:

```bash
RUSTUP_TOOLCHAIN=1.100.1 cargo build -p akort-mobile-ffi --target aarch64-apple-ios-sim
# or for device:
RUSTUP_TOOLCHAIN=1.100.1 cargo build -p akort-mobile-ffi --target aarch64-apple-ios
```

Then generate the Xcode project and run tests:

```bash
cd apps/mobile-ios
xcodegen generate

xcodebuild test \
  -scheme Akort \
  -destination "platform=iOS Simulator,id=$SIMULATOR_UDID" \
  -only-testing:AkortUITests
```

## Backend Modes and Environment Variables

`AKORT_BACKEND_MODE` selects the client backend:

- `shadow` (default) — deterministic in-memory Shadow client for UI tests and local work.
- `grpc` — gRPC fixture parity runs; requires `AKORT_GRPC_ENDPOINT`. Falls back to Shadow when the endpoint is unset.
- `paired` — paired-host mode backed by `FfiAkortMobileClient.connectPaired`; falls back to Shadow when no local host store is available.

Supported environment variables:

- `AKORT_BACKEND_MODE` — `shadow` | `grpc` | `paired`.
- `AKORT_GRPC_ENDPOINT` — gRPC endpoint used when `AKORT_BACKEND_MODE=grpc`.
- `AKORT_ENVIRONMENT_ID` — environment id (default `env-studio`; fallback initial env id in paired mode).
- `AKORT_PRINCIPAL_ID` — principal id (default `principal-ios`).
- `AKORT_DEVICE_ID` — device id (default `ios-local`).
- `AKORT_DEVICE_LABEL` — device label in paired mode (default `Akort iOS`).
- `AKORT_STORAGE_DIR` — local storage directory for the FFI client.
- `AKORT_INITIAL_ENV_ID` — initial environment id used in paired mode when set; otherwise paired mode falls back to `AKORT_ENVIRONMENT_ID`.

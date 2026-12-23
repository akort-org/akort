# Akort Android (Jetpack Compose Material 3)

Native Jetpack Compose Material 3 mobile command center for Akort, targeting Android API 28–35 and consuming the shared Rust client (`client/mobile-ffi`) via UniFFI (`0.33.0`, Rust `1.100.1`, edition `2024`).

## Layout

- `settings.gradle.kts`, `build.gradle.kts`, `app/build.gradle.kts` — Gradle Kotlin DSL project configuration.
- `app/src/main/java/dev/akort/theme/AkortTheme.kt` — 7-level OLED color ladder (dynamic color and tonal elevation overrides disabled), Material 3 dimensions (`48dp` targets, `96dp` top bar, `80dp` nav bar with `64×32 r16` `#222F4A` tint pill, `r16` `72dp` cards, `r28` composer/sheet, `152×56 r16` Extended FAB), 7 exact agent states + `Reconnecting` overlay badge, and Pin Block Canvas mark.
- `app/src/main/java/dev/akort/bridge/AkortBridge.kt` — `StateFlow`-backed `AkortMobileViewModel` and `AkortMobileClient` wrapping `dev.akort.ffi` (`BackendMode`, `RecoveryBatch` revision-ordered banner projection, `AccountLifecycleStatus`, `FallbackChain`, `FailbackPolicy`, offline outbox).
- `app/src/main/java/dev/akort/MainActivity.kt` — Root `Scaffold` with 4-destination Material 3 `NavigationBar` (`Missions · Tree · Needs you · Settings`) and Back stack order (IME → sheet → route).
- `app/src/main/java/dev/akort/ui/` — Boards `301`–`306` (`MissionsScreen`, `ThreadScreen`, `TreeOutlineScreen`, `InboxScreen`, `SettingsScreen`, `AccountsScreen`).
- `app/src/main/res/values/strings.xml` — Localized string resources.
- `app/src/androidTest/java/dev/akort/` — `CommandCenterTest.kt` and `RoutingTest.kt`.

## Generating UniFFI Kotlin Bindings and JNI Libraries

Build per-ABI `cdylib` artifacts from the workspace root with `cargo-ndk` and generate Kotlin bindings into `app/src/main/java/dev/akort/ffi/` (kept out of handwritten screens):

```bash
RUSTUP_TOOLCHAIN=1.100.1 cargo ndk \
  -t arm64-v8a \
  -t x86_64 \
  -o apps/mobile-android/app/src/main/jniLibs \
  build --release -p akort-mobile-ffi

RUSTUP_TOOLCHAIN=1.100.1 cargo run -p akort-mobile-ffi --bin uniffi-bindgen -- \
  generate --library apps/mobile-android/app/src/main/jniLibs/arm64-v8a/libakort_mobile_ffi.so \
  --language kotlin \
  --out-dir apps/mobile-android/app/src/main/java
```

## Running Instrumented Tests

```bash
cd apps/mobile-android
./gradlew :app:connectedDebugAndroidTest
```

Capture boards `301`–`306` at `390×844dp` against the Shadow client first, then repeat with the isolated gRPC fixture by changing only backend construction.

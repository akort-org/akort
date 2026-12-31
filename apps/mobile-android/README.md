# Akort Android (Jetpack Compose Material 3)

Native Jetpack Compose Material 3 mobile command center for Akort, targeting Android API 28–35 and consuming the shared Rust client (`client/mobile-ffi`) via UniFFI (`0.33.0`, Rust `1.100.1`, edition `2024`).

## Layout

- `gradlew`, `gradlew.bat`, `gradle/wrapper/` — Gradle 8.10.2 wrapper with verified `distributionSha256Sum`.
- `gradle.properties`, `settings.gradle.kts`, `build.gradle.kts`, `app/build.gradle.kts` — Gradle Kotlin DSL project configuration (`android.useAndroidX=true`).
- `app/src/main/res/mipmap-anydpi-v26/` and `app/src/main/res/mipmap-*/` — Adaptive launcher icon and density mipmap PNGs generated from `brand/app-icon.svg`.
- `app/src/main/java/dev/akort/theme/AkortTheme.kt` — 7-level OLED color ladder (dynamic color and tonal elevation overrides disabled), Material 3 dimensions (`48dp` targets, `96dp` top bar, `80dp` nav bar with `64×32 r16` `#222F4A` tint pill, `r16` `72dp` cards, `r28` composer/sheet, `152×56 r16` Extended FAB), 7 exact agent states + `Reconnecting` overlay badge, and Pin Block Canvas mark.
- `app/src/main/java/dev/akort/bridge/AkortBridge.kt` — `StateFlow`-backed `AkortMobileViewModel` and `AkortMobileClient` wrapping `dev.akort.ffi` (`BackendMode`, `RecoveryBatch` revision-ordered banner projection, `AccountLifecycleStatus`, `FallbackChain`, `FailbackPolicy`, offline outbox).
- `app/src/main/java/dev/akort/MainActivity.kt` — Root `Scaffold` with 4-destination Material 3 `NavigationBar` (`Missions · Tree · Needs you · Settings`) and Back stack order (IME → sheet → route).
- `app/src/main/java/dev/akort/ui/` — Boards `301`–`306` (`MissionsScreen`, `ThreadScreen`, `TreeOutlineScreen`, `InboxScreen`, `SettingsScreen`, `AccountsScreen`).
- `app/src/main/res/values/strings.xml` — Localized string resources.
- `app/src/androidTest/java/dev/akort/` — `CommandCenterTest.kt` and `RoutingTest.kt`.

## Building Debug and Release APKs

- **Debug:** native library compilation is opt-in so pure-JVM Gradle tasks work without an NDK:
  ```bash
  cd apps/mobile-android
  ./gradlew assembleDebug -Pakort.buildRustJniLibs=true
  ```
- **Release:** `mergeReleaseJniLibFolders` always builds `libakort_mobile_ffi.so` for `akort.rustAbis` (default `arm64-v8a,x86_64`), and `ndk.abiFilters` restricts the APK to those exact ABIs. Release signing reads `ANDROID_KEYSTORE_PATH`, `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS`, and `ANDROID_KEY_PASSWORD` from the environment and fails with a message naming any missing variable. Pass `-Pakort.versionCode=<int>` to override the default `versionCode` (`10000`).
  ```bash
  cd apps/mobile-android
  ./gradlew assembleRelease -Pakort.versionCode=10001
  ../../scripts/release/check-apk.sh app/build/outputs/apk/release/app-release.apk \
    --cert-sha256 "$ANDROID_CERT_SHA256"
  ```

## Regenerating UniFFI Bindings

`uniffi-bindgen --library` inspects symbols that stripped release builds remove, so regenerate committed bindings from a debug build of `akort-mobile-ffi`:

```bash
cargo build -p akort-mobile-ffi
cargo run -p akort-mobile-ffi --bin uniffi-bindgen -- \
  generate --library target/debug/libakort_mobile_ffi.so \
  --language kotlin \
  --config client/mobile-ffi/uniffi.toml \
  --out-dir client/mobile-ffi/bindings/kotlin
cargo run -p akort-mobile-ffi --bin uniffi-bindgen -- \
  generate --library target/debug/libakort_mobile_ffi.so \
  --language swift \
  --config client/mobile-ffi/uniffi.toml \
  --out-dir client/mobile-ffi/bindings/swift
```

## Regenerating Launcher Icons

```bash
for spec in mdpi:48 hdpi:72 xhdpi:96 xxhdpi:144 xxxhdpi:192; do
  density="${spec%%:*}"
  size="${spec##*:}"
  rsvg-convert -w "$size" -h "$size" brand/app-icon.svg \
    -o "apps/mobile-android/app/src/main/res/mipmap-${density}/ic_launcher.png"
  cp "apps/mobile-android/app/src/main/res/mipmap-${density}/ic_launcher.png" \
    "apps/mobile-android/app/src/main/res/mipmap-${density}/ic_launcher_round.png"
done
```

## Running Instrumented Tests

```bash
cd apps/mobile-android
./gradlew :app:connectedDebugAndroidTest
```

Capture boards `301`–`306` at `390×844dp` against the Shadow client first, then repeat with the isolated gRPC fixture by changing only backend construction.

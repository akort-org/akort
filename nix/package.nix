{
  lib,
  stdenv,
  rustPlatform,
  pkg-config,
  protobuf,
  librsvg,
  libicns,
  bubblewrap,
  dbus,
  sqlite,
  fontconfig,
  freetype,
  libxkbcommon,
  wayland,
  vulkan-loader,
  libx11,
  libxcb,
  libxcursor,
  libxi,
  libxrandr,
}:

let
  cargoToml = lib.importTOML ../Cargo.toml;
  isLinux = stdenv.hostPlatform.isLinux;

  runtimeLibs = lib.optionals isLinux [
    vulkan-loader
    wayland
    libxkbcommon
    libx11
    libxcb
    libxcursor
    libxi
    libxrandr
    fontconfig
    freetype
  ];
in
rustPlatform.buildRustPackage {
  pname = "akort";
  inherit (cargoToml.workspace.package) version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../rust-toolchain.toml
      ../core
      ../client
      ../providers
      ../daemon
      ../ui
      ../apps/mcp-bridge
      ../apps/browser-host
      ../apps/desktop
      ../proto
      ../assets
      ../brand
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;

  postPatch = ''
    substituteInPlace Cargo.toml \
      --replace-fail 'features = ["wayland", "x11"]' 'features = ["wayland", "x11", "runtime_shaders"]'
  ''
  + lib.optionalString isLinux ''
    substituteInPlace daemon/containment/src/containment/mod.rs \
      --replace-fail '"/usr/bin/bwrap"' '"${lib.getExe bubblewrap}"'
  '';

  nativeBuildInputs = [
    pkg-config
    protobuf
  ]
  ++ lib.optionals stdenv.hostPlatform.isDarwin [
    librsvg
    libicns
  ];

  buildInputs = [ sqlite ] ++ lib.optionals isLinux ([ dbus ] ++ runtimeLibs);

  env.PROTOC = lib.getExe protobuf;

  cargoBuildFlags = [
    "-p"
    "akort-daemon"
    "-p"
    "akort-mcp-bridge"
    "-p"
    "akort-desktop"
    "-p"
    "akort-browser-host"
    "-p"
    "akort-shim"
    "--bin"
    "akortd"
    "--bin"
    "akort-mcp-bridge"
    "--bin"
    "akort-desktop"
    "--bin"
    "akort-browser-host"
    "--bin"
    "akort-shim"
  ];

  doCheck = false;

  postInstall = ''
    ln -s akort-mcp-bridge $out/bin/akort-run
  ''
  + lib.optionalString stdenv.hostPlatform.isDarwin ''
    app=$out/Applications/Akort.app/Contents
    mkdir -p $app/MacOS $app/Resources
    ln -s $out/bin/akort-desktop $app/MacOS/akort-desktop
    icons=$(mktemp -d)
    for size in 16 32 128 256 512; do
      rsvg-convert -w $size -h $size brand/app-icon.svg -o $icons/icon_$size.png
    done
    png2icns $app/Resources/Akort.icns $icons/icon_{16,32,128,256,512}.png
    cat > $app/Info.plist <<EOF
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0">
    <dict>
      <key>CFBundleExecutable</key><string>akort-desktop</string>
      <key>CFBundleIdentifier</key><string>dev.akort.desktop</string>
      <key>CFBundleName</key><string>Akort</string>
      <key>CFBundleDisplayName</key><string>Akort</string>
      <key>CFBundleIconFile</key><string>Akort</string>
      <key>CFBundlePackageType</key><string>APPL</string>
      <key>CFBundleShortVersionString</key><string>${cargoToml.workspace.package.version}</string>
      <key>NSHighResolutionCapable</key><true/>
    </dict>
    </plist>
    EOF
  ''
  + lib.optionalString isLinux ''
    install -Dm644 brand/app-icon.svg $out/share/icons/hicolor/scalable/apps/akort.svg
    install -Dm644 /dev/stdin $out/share/applications/akort.desktop <<EOF
    [Desktop Entry]
    Type=Application
    Name=Akort
    Comment=Orchestration-first coding agent platform
    Exec=akort-desktop
    Icon=akort
    Terminal=false
    Categories=Development;
    EOF
  '';

  postFixup = lib.optionalString isLinux ''
    patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/akort-desktop
  '';

  passthru = { inherit runtimeLibs; };

  meta = {
    description = "Orchestration-first coding agent platform: Rust daemon and native GPUI desktop";
    homepage = "https://akort.dev";
    license = lib.licenses.agpl3Only;
    mainProgram = "akort-desktop";
    platforms = lib.platforms.linux ++ lib.platforms.darwin;
  };
}

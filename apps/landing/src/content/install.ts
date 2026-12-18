const GITHUB = "https://github.com/akort-org/akort";

export const INSTALL_COPY = {
  id: "install",
  headingId: "install-heading",
  heading: "Take back the loop",
  blockLabel: "Install Akort 1.0.0",
  commandsLabel: "Install commands for Akort 1.0.0",
  lines: [
    {
      id: "releases",
      comment:
        "# Signed 1.0.0 binaries on GitHub Releases: macOS arm64/x86_64, Linux x86_64/aarch64, Windows x86_64",
    },
    { id: "releases-url", comment: "# https://github.com/akort-org/akort/releases" },
    {
      id: "extensions",
      comment: "# Browser extension: Chrome MV3 (.zip) and Firefox (.xpi) packages are attached to the same release",
    },
    { id: "nix-comment", comment: "# Or run with Nix" },
    { id: "nix", command: "nix run github:akort-org/akort" },
    { id: "source-comment", comment: "# Or build from source" },
    { id: "clone", command: "git clone https://github.com/akort-org/akort && cd akort" },
    {
      id: "build",
      command:
        "cargo build --release -p akort-daemon -p akort-shim -p akort-mcp-bridge -p akort-desktop -p akort-browser-host",
    },
    {
      id: "terminal-1",
      comment:
        "# Terminal 1: start the local daemon with a state dir and point your agent at the MCP bridge",
    },
    {
      id: "daemon",
      command:
        './target/release/akortd --state-dir "${AKORT_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/akort}" --mcp-bridge "$PWD/target/release/akort-mcp-bridge"',
    },
    {
      id: "terminal-2",
      comment:
        "# Terminal 2 (in the akort checkout): launch the desktop app and create your first project",
    },
    { id: "desktop", command: "./target/release/akort-desktop" },
  ],
  copy: {
    idle: "Copy",
    copied: "Copied",
    failed: "Select and copy",
    idleAriaLabel: "Copy all install commands",
    copiedAnnounce: "Install commands copied to clipboard.",
    failedAnnounce: "Copy failed. The commands are selected; press Ctrl+C or Command+C to copy them.",
  },
  note: "Akort 1.0.0 is available now on GitHub Releases",
  github: { label: "GitHub (AGPL-3.0)", href: GITHUB, ariaLabel: "Akort source on GitHub, licensed AGPL-3.0" },
} as const;

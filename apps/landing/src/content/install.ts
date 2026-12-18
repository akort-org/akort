const GITHUB = "https://github.com/akort-org/akort";

export const INSTALL_COPY = {
  id: "install",
  headingId: "install-heading",
  heading: "Take back the loop",
  blockLabel: "Build from source (Linux)",
  commandsLabel: "Build from source commands for Linux",
  lines: [
    { id: "clone", command: "git clone https://github.com/akort-org/akort && cd akort" },
    {
      id: "build",
      command: "cargo build --release -p akort-daemon -p akort-mcp-bridge -p akort-desktop",
    },
    {
      id: "terminal-1",
      comment:
        "# Terminal 1: start the local daemon with a state dir and point your agent at the MCP bridge",
    },
    { id: "os-note", comment: "# Linux only for now: macOS builds are coming" },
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
    idleAriaLabel: "Copy all build commands",
    copiedAnnounce: "Build commands copied to clipboard.",
    failedAnnounce: "Copy failed. The commands are selected; press Ctrl+C or Command+C to copy them.",
  },
  note: "1.0.0 desktop installers coming soon",
  github: { label: "GitHub (AGPL-3.0)", href: GITHUB, ariaLabel: "Akort source on GitHub, licensed AGPL-3.0" },
} as const;

const GITHUB = "https://github.com/akort-org/akort";
const GITHUB_RELEASES = `${GITHUB}/releases`;

export type InstallOs = "windows" | "linux" | "macos";

export interface InstallLineComment {
  readonly id: string;
  readonly comment: string;
}

export interface InstallLineCommand {
  readonly id: string;
  readonly command: string;
}

export type InstallLine = InstallLineComment | InstallLineCommand;

export interface InstallTabSpec {
  readonly id: InstallOs;
  readonly label: string;
  readonly badge?: string;
  readonly blockLabel: string;
  readonly commandsLabel: string;
  readonly copyAriaLabel: string;
  readonly lines: readonly InstallLine[];
}

export interface InstallNavigatorLike {
  readonly userAgentData?: { readonly platform?: string } | undefined;
  readonly platform?: string | undefined;
  readonly userAgent?: string | undefined;
}

const BUILD_COMMANDS: readonly InstallLine[] = [
  { id: "clone", command: "git clone https://github.com/akort-org/akort && cd akort" },
  {
    id: "build",
    command:
      "cargo build --release -p akort-daemon -p akort-shim -p akort-mcp-bridge -p akort-desktop -p akort-browser-host",
  },
];

const DAEMON_COMMAND: InstallLineCommand = {
  id: "daemon",
  command:
    './target/release/akortd --state-dir "${AKORT_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/akort}" --mcp-bridge "$PWD/target/release/akort-mcp-bridge"',
};

const DESKTOP_COMMAND: InstallLineCommand = {
  id: "desktop",
  command: "./target/release/akort-desktop",
};

const EXTENSIONS_COMMENT: InstallLineComment = {
  id: "extensions",
  comment: "# Browser extension: Chrome MV3 (.zip) and Firefox (.xpi) packages are attached to the same release",
};

const UNIX_TAIL: readonly InstallLine[] = [
  EXTENSIONS_COMMENT,
  { id: "nix-comment", comment: "# Or run with Nix" },
  { id: "nix", command: "nix run github:akort-org/akort" },
  { id: "source-comment", comment: "# Or build from source" },
  ...BUILD_COMMANDS,
  {
    id: "terminal-1",
    comment:
      "# Terminal 1: start the local daemon with a state dir and point your agent at the MCP bridge",
  },
  DAEMON_COMMAND,
  {
    id: "terminal-2",
    comment:
      "# Terminal 2 (in the akort checkout): launch the desktop app and create your first project",
  },
  DESKTOP_COMMAND,
];

export const INSTALL_TABS: readonly InstallTabSpec[] = [
  {
    id: "windows",
    label: "Windows",
    badge: "soon",
    blockLabel: "Install Akort 0.1.0 · Windows (soon)",
    commandsLabel: "Install commands for Akort 0.1.0 on Windows",
    copyAriaLabel: "Copy Windows install commands",
    lines: [
      {
        id: "releases",
        comment:
          "# Native Windows x86_64 installers/binaries for 0.1.0 are coming soon on GitHub Releases",
      },
      {
        id: "signing",
        comment: "# Signed via SignPath Foundation — https://github.com/akort-org/akort/releases",
      },
      EXTENSIONS_COMMENT,
      { id: "wsl-comment", comment: "# Until then, build from source inside WSL2 (Ubuntu/Debian)" },
      ...BUILD_COMMANDS,
      {
        id: "wsl-daemon",
        comment: "# In WSL2: start the local daemon and point your agent at the MCP bridge",
      },
      DAEMON_COMMAND,
      { id: "wsl-desktop", comment: "# Launch the desktop app (WSLg or native Windows release when ready)" },
      DESKTOP_COMMAND,
    ],
  },
  {
    id: "linux",
    label: "Linux",
    blockLabel: "Install Akort 0.1.0 · Linux",
    commandsLabel: "Install commands for Akort 0.1.0 on Linux",
    copyAriaLabel: "Copy Linux install commands",
    lines: [
      {
        id: "releases",
        comment: "# Akort 0.1.0 binaries on GitHub Releases: linux-x86_64 / linux-aarch64 (.tar.gz)",
      },
      { id: "releases-url", comment: `# ${GITHUB_RELEASES}` },
      ...UNIX_TAIL,
    ],
  },
  {
    id: "macos",
    label: "macOS",
    blockLabel: "Install Akort 0.1.0 · macOS",
    commandsLabel: "Install commands for Akort 0.1.0 on macOS",
    copyAriaLabel: "Copy macOS install commands",
    lines: [
      {
        id: "releases",
        comment: "# Akort 0.1.0 binaries on GitHub Releases: macos-arm64 / macos-x86_64 (.tar.gz)",
      },
      { id: "releases-url", comment: `# ${GITHUB_RELEASES}` },
      ...UNIX_TAIL,
    ],
  },
] as const;

export const DEFAULT_INSTALL_OS: InstallOs = "linux";

export const INSTALL_COPY = {
  id: "install",
  headingId: "install-heading",
  heading: "Take back the loop",
  switcherLabel: "Operating system",
  tabs: INSTALL_TABS,
  copy: {
    idle: "Copy",
    copied: "Copied",
    failed: "Select and copy",
    idleAriaLabel: "Copy all install commands",
    copiedAnnounce: "Install commands copied to clipboard.",
    failedAnnounce: "Copy failed. The commands are selected; press Ctrl+C or Command+C to copy them.",
  },
  note: {
    prefix: "Akort 0.1.0 is available now on ",
    linkLabel: "GitHub Releases",
    href: GITHUB_RELEASES,
  },
  signing: {
    prefix: "Free Windows code signing provided by ",
    provider: {
      label: "SignPath.io",
      href: "https://signpath.io/?utm_source=foundation&utm_medium=github&utm_campaign=akort",
    },
    middle: ", certificate by ",
    foundation: {
      label: "SignPath Foundation",
      href: "https://signpath.org/?utm_source=foundation&utm_medium=github&utm_campaign=akort",
    },
    policyPrefix: ". See our ",
    policy: {
      label: "Code Signing Policy",
      href: `${GITHUB}#code-signing-policy`,
    },
    suffix: ".",
  },
  github: { label: "GitHub (AGPL-3.0)", href: GITHUB, ariaLabel: "Akort source on GitHub, licensed AGPL-3.0" },
} as const;

const MOBILE_OS_TOKEN = /\b(?:iphone|ipad|ipod|android|ios)\b/i;
const WINDOWS_OS_TOKEN = /\b(?:windows|win(?:32|64|nt)?|wow64)\b/i;
const MACOS_OS_TOKEN = /\b(?:macos|mac os x|macintosh|macintel|macppc|mac68k|darwin|mac)\b/i;
const LINUX_OS_TOKEN = /\blinux\b/i;

function classifyInstallOs(candidate: string): InstallOs | null {
  if (MOBILE_OS_TOKEN.test(candidate)) return DEFAULT_INSTALL_OS;
  if (WINDOWS_OS_TOKEN.test(candidate)) return "windows";
  if (MACOS_OS_TOKEN.test(candidate)) return "macos";
  if (LINUX_OS_TOKEN.test(candidate)) return "linux";
  return null;
}

export function detectInstallOs(nav?: InstallNavigatorLike | null): InstallOs {
  const source: InstallNavigatorLike | null =
    nav === undefined ? (typeof navigator !== "undefined" ? (navigator as InstallNavigatorLike) : null) : nav;
  if (!source) return DEFAULT_INSTALL_OS;
  const candidates = [source.userAgentData?.platform, source.platform, source.userAgent];
  for (const raw of candidates) {
    if (typeof raw !== "string" || raw.trim().length === 0) continue;
    const detected = classifyInstallOs(raw);
    if (detected !== null) return detected;
  }
  return DEFAULT_INSTALL_OS;
}

export function getInstallTab(os: InstallOs): InstallTabSpec {
  return INSTALL_TABS.find((tab) => tab.id === os) ?? INSTALL_TABS[1]!;
}

export function formatInstallCommands(tab: InstallTabSpec): string {
  return tab.lines.map((line) => ("comment" in line ? line.comment : line.command)).join("\n");
}

export function getNextInstallTabIndex(currentIndex: number, key: string, count = INSTALL_TABS.length): number | null {
  if (count <= 0) return null;
  if (key === "ArrowRight") return (currentIndex + 1) % count;
  if (key === "ArrowLeft") return (currentIndex - 1 + count) % count;
  if (key === "Home") return 0;
  if (key === "End") return count - 1;
  return null;
}

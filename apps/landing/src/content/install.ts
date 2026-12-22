const GITHUB = "https://github.com/akort-org/akort";
const GITHUB_RELEASES = `${GITHUB}/releases`;
const VERSION = "0.1.0";
const RELEASE_DOWNLOAD = `${GITHUB_RELEASES}/download/v${VERSION}`;

export type InstallOs = "windows" | "linux" | "macos";
export type InstallMethodId = "release" | "nix" | "cargo" | "installer" | "wsl2";

export interface InstallLineCommand {
  readonly id: string;
  readonly command: string;
}

export interface InstallMethodSpec {
  readonly id: InstallMethodId;
  readonly label: string;
  readonly badge?: string;
  readonly commandsLabel: string;
  readonly copyAriaLabel: string;
  readonly lines: readonly InstallLineCommand[];
  readonly notice?: {
    readonly title: string;
    readonly body: string;
  };
  readonly footnote?: string;
}

export interface InstallTabSpec {
  readonly id: InstallOs;
  readonly label: string;
  readonly badge?: string;
  readonly defaultMethod: InstallMethodId;
  readonly methods: readonly InstallMethodSpec[];
}

export interface InstallNavigatorLike {
  readonly userAgentData?: { readonly platform?: string } | undefined;
  readonly platform?: string | undefined;
  readonly userAgent?: string | undefined;
}

const SOURCE_BUILD_LINES: readonly InstallLineCommand[] = [
  { id: "clone", command: "git clone https://github.com/akort-org/akort && cd akort" },
  {
    id: "build",
    command:
      "cargo build --release -p akort-daemon -p akort-shim -p akort-mcp-bridge -p akort-desktop -p akort-browser-host",
  },
  { id: "run", command: "./target/release/akort-desktop" },
];

const NIX_LINES: readonly InstallLineCommand[] = [
  { id: "nix", command: "nix run github:akort-org/akort" },
];

export const INSTALL_TABS: readonly InstallTabSpec[] = [
  {
    id: "windows",
    label: "Windows",
    badge: "soon",
    defaultMethod: "installer",
    methods: [
      {
        id: "installer",
        label: "Installer",
        badge: "soon",
        commandsLabel: "Windows installer availability for Akort 0.1.0",
        copyAriaLabel: "Copy Windows release URL",
        lines: [],
        notice: {
          title: `Native Windows x86_64 builds for ${VERSION} are coming soon.`,
          body: "Signed via SignPath Foundation on GitHub Releases. Switch to WSL2 to build and run Akort today.",
        },
        footnote: "Chrome MV3 (.zip) and Firefox (.xpi) extensions ship on GitHub Releases.",
      },
      {
        id: "wsl2",
        label: "WSL2",
        commandsLabel: "Install commands for Akort 0.1.0 in WSL2",
        copyAriaLabel: "Copy WSL2 install commands",
        lines: SOURCE_BUILD_LINES,
        footnote: "Run inside Ubuntu or Debian WSL2 (requires Rust 1.100+ and WSLg).",
      },
    ],
  },
  {
    id: "linux",
    label: "Linux",
    defaultMethod: "release",
    methods: [
      {
        id: "release",
        label: "Release",
        commandsLabel: "Release archive install commands for Akort 0.1.0 on Linux",
        copyAriaLabel: "Copy Linux release install commands",
        lines: [
          {
            id: "fetch",
            command: `curl -fLO ${RELEASE_DOWNLOAD}/akort-${VERSION}-linux-x86_64.tar.gz`,
          },
          {
            id: "extract",
            command: `tar -xzf akort-${VERSION}-linux-x86_64.tar.gz && ./akort-${VERSION}-linux-x86_64/akort-desktop`,
          },
        ],
        footnote: `Also available for linux-aarch64, plus Chrome (.zip) and Firefox (.xpi) on GitHub Releases.`,
      },
      {
        id: "nix",
        label: "Nix",
        commandsLabel: "Nix install command for Akort 0.1.0 on Linux",
        copyAriaLabel: "Copy Linux Nix command",
        lines: NIX_LINES,
        footnote: "Flake ships package, NixOS module, and devShell for x86_64 and aarch64.",
      },
      {
        id: "cargo",
        label: "Cargo",
        commandsLabel: "Source build commands for Akort 0.1.0 on Linux",
        copyAriaLabel: "Copy Linux Cargo build commands",
        lines: SOURCE_BUILD_LINES,
        footnote: "Requires Rust 1.100+ (edition 2024). akort-desktop starts akortd automatically.",
      },
    ],
  },
  {
    id: "macos",
    label: "macOS",
    defaultMethod: "release",
    methods: [
      {
        id: "release",
        label: "Release",
        commandsLabel: "Release archive install commands for Akort 0.1.0 on macOS",
        copyAriaLabel: "Copy macOS release install commands",
        lines: [
          {
            id: "fetch",
            command: `curl -fLO ${RELEASE_DOWNLOAD}/akort-${VERSION}-macos-arm64.tar.gz`,
          },
          {
            id: "extract",
            command: `tar -xzf akort-${VERSION}-macos-arm64.tar.gz && ./akort-${VERSION}-macos-arm64/akort-desktop`,
          },
        ],
        footnote: `Also available for macos-x86_64, plus Chrome (.zip) and Firefox (.xpi) on GitHub Releases.`,
      },
      {
        id: "nix",
        label: "Nix",
        commandsLabel: "Nix install command for Akort 0.1.0 on macOS",
        copyAriaLabel: "Copy macOS Nix command",
        lines: NIX_LINES,
        footnote: "Flake ships package, nix-darwin module, and devShell for Apple Silicon and Intel.",
      },
      {
        id: "cargo",
        label: "Cargo",
        commandsLabel: "Source build commands for Akort 0.1.0 on macOS",
        copyAriaLabel: "Copy macOS Cargo build commands",
        lines: SOURCE_BUILD_LINES,
        footnote: "Requires Rust 1.100+ (edition 2024). akort-desktop starts akortd automatically.",
      },
    ],
  },
] as const;

export const DEFAULT_INSTALL_OS: InstallOs = "linux";

export const INSTALL_COPY = {
  id: "install",
  headingId: "install-heading",
  heading: "Take back the loop",
  switcherLabel: "Operating system",
  methodSwitcherLabel: "Install method",
  tabs: INSTALL_TABS,
  copy: {
    idle: "Copy",
    copied: "Copied",
    failed: "Select and copy",
    idleAriaLabel: "Copy install commands",
    copiedAnnounce: "Install commands copied to clipboard.",
    failedAnnounce: "Copy failed. The commands are selected; press Ctrl+C or Command+C to copy them.",
  },
  releasesButton: {
    label: "Releases",
    href: GITHUB_RELEASES,
    ariaLabel: "Open Akort 0.1.0 releases on GitHub",
  },
  note: {
    prefix: `Akort ${VERSION} is available now on `,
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

export function getInstallMethod(tab: InstallTabSpec, methodId?: InstallMethodId): InstallMethodSpec {
  return (
    tab.methods.find((method) => method.id === (methodId ?? tab.defaultMethod)) ?? tab.methods[0]!
  );
}

export function formatInstallCommands(tab: InstallTabSpec, methodId?: InstallMethodId): string {
  const method = getInstallMethod(tab, methodId);
  if (method.lines.length > 0) {
    return method.lines.map((line) => line.command).join("\n");
  }
  return method.notice ? `${method.notice.title}\n${method.notice.body}` : GITHUB_RELEASES;
}

export function getNextInstallTabIndex(currentIndex: number, key: string, count = INSTALL_TABS.length): number | null {
  if (count <= 0) return null;
  if (key === "ArrowRight") return (currentIndex + 1) % count;
  if (key === "ArrowLeft") return (currentIndex - 1 + count) % count;
  if (key === "Home") return 0;
  if (key === "End") return count - 1;
  return null;
}

import pkg from "../../package.json";

const GITHUB = "https://github.com/akort-org/akort";
const GITHUB_RELEASES = `${GITHUB}/releases`;
const VERSION = pkg.version;

export type InstallOs = "windows" | "linux" | "macos";
export type InstallMethodId = "curl" | "nix" | "cargo" | "installer";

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

const CURL_INSTALL_LINES: readonly InstallLineCommand[] = [
  { id: "curl", command: "curl -fsSL https://akort.dev/install.sh | sh" },
];

const UNIX_CARGO_LINES: readonly InstallLineCommand[] = [
  { id: "clone", command: "git clone https://github.com/akort-org/akort && cd akort" },
  {
    id: "build",
    command:
      "cargo build --release -p akort-daemon -p akort-shim -p akort-mcp-bridge -p akort-desktop -p akort-browser-host",
  },
  { id: "run", command: "./target/release/akort-desktop" },
];

const WINDOWS_CARGO_LINES: readonly InstallLineCommand[] = [
  { id: "clone", command: "git clone https://github.com/akort-org/akort; cd akort" },
  {
    id: "build",
    command:
      "cargo build --release -p akort-daemon -p akort-mcp-bridge -p akort-desktop -p akort-browser-host",
  },
  { id: "run", command: ".\\target\\release\\akort-desktop.exe" },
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
        commandsLabel: `Windows installer availability for Akort ${VERSION}`,
        copyAriaLabel: "Copy Windows release URL",
        lines: [],
        notice: {
          title: "Native Windows x86_64 installers are coming soon.",
          body: "Signed via SignPath Foundation on GitHub Releases. Switch to Cargo to build natively on Windows today.",
        },
        footnote: "Chrome MV3 (.zip) and Firefox (.xpi) extensions ship on GitHub Releases.",
      },
      {
        id: "cargo",
        label: "Cargo",
        commandsLabel: `Native Windows Cargo build commands for Akort ${VERSION}`,
        copyAriaLabel: "Copy Windows Cargo build commands",
        lines: WINDOWS_CARGO_LINES,
        footnote: "Requires Rust 1.100+ (MSVC toolchain). akort-desktop.exe starts akortd automatically.",
      },
    ],
  },
  {
    id: "linux",
    label: "Linux",
    defaultMethod: "curl",
    methods: [
      {
        id: "curl",
        label: "curl",
        commandsLabel: "Install command for Akort on Linux",
        copyAriaLabel: "Copy Linux curl install command",
        lines: CURL_INSTALL_LINES,
        footnote: "Fetches the latest release for x86_64 or aarch64, verifies SHA-256, and installs into ~/.local/bin.",
      },
      {
        id: "nix",
        label: "Nix",
        commandsLabel: "Nix install command for Akort on Linux",
        copyAriaLabel: "Copy Linux Nix command",
        lines: NIX_LINES,
        footnote: "Flake ships package, NixOS module, and devShell for x86_64 and aarch64.",
      },
      {
        id: "cargo",
        label: "Cargo",
        commandsLabel: "Source build commands for Akort on Linux",
        copyAriaLabel: "Copy Linux Cargo build commands",
        lines: UNIX_CARGO_LINES,
        footnote: "Requires Rust 1.100+ (edition 2024). akort-desktop starts akortd automatically.",
      },
    ],
  },
  {
    id: "macos",
    label: "macOS",
    defaultMethod: "curl",
    methods: [
      {
        id: "curl",
        label: "curl",
        commandsLabel: "Install command for Akort on macOS",
        copyAriaLabel: "Copy macOS curl install command",
        lines: CURL_INSTALL_LINES,
        footnote: "Fetches the latest release for Apple Silicon or Intel, verifies SHA-256, and installs into ~/.local/bin.",
      },
      {
        id: "cargo",
        label: "Cargo",
        commandsLabel: "Source build commands for Akort on macOS",
        copyAriaLabel: "Copy macOS Cargo build commands",
        lines: UNIX_CARGO_LINES,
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
    ariaLabel: "Open Akort releases on GitHub",
  },
  note: {
    prefix: `Akort ${VERSION} binaries and browser extensions are on `,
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

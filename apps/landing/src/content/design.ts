import { DESIGN_GITHUB_URL } from "./en";

const INSTALL_SCRIPT = "https://raw.githubusercontent.com/akort-org/akort-design/main/packaging/install.sh";

/** One code line. `parts` sit on one line on desktop and stack, indented, on phones. */
export interface CodeLine {
  readonly indent: number;
  readonly parts: readonly string[];
}

export interface InstallRow {
  readonly name: string;
  readonly command?: string;
  readonly link?: { readonly text: string; readonly href: string };
}

export const DESIGN_HERO = {
  titleLine1: "Render Figma files.",
  titleLine2: "Without Figma",
  sub: "A Rust command line tool and library that turns .fig files into PNG or SVG, and keeps designs as text in Git.",
  installCta: "Install akort-design",
  githubCta: "View on GitHub",
  docsCta: "Read the docs",
  command: ["akort-design render", "screens/plan.akd -s 2 -o plan.png"],
  commandNote: "This is its output, not a screenshot.",
  imageAlt:
    "An app screen rendered by akort-design: a project sidebar, a coordinator thread, and a three-phase plan canvas with status cards.",
} as const;

export const DESIGN_PARITY = {
  titleStart: "100% Figma parity",
  titleEnd: "+ bugfixes.",
  titleMuted: "The bugs were Figma's.",
  body: "12,174 of about 1.04 billion pixels differ at all, across 2,676 screens from six real designs. That is 100.00% to two decimals, or 99.9997% without Figma's own bugs.",
  systems: [
    { id: "dashstack", label: "DashStack" },
    { id: "material", label: "Material 3" },
    { id: "carbon", label: "IBM Carbon v11" },
    { id: "sds", label: "Figma SDS" },
    { id: "umcode", label: "Umcode" },
    { id: "vesuvite", label: "Vesuvite" },
  ],
  mapCaption:
    "Area map of all compared pixels, split by design system. The 12,174 changed pixels are the small amber square, drawn at the same scale.",
  changed: "12,174 changed pixels",
  changedNote: "all six systems, same scale",
  splitNote: "That square, magnified",
  split: [
    {
      id: "figma",
      pixels: 9241,
      about: "Figma's own renderer bugs and non-determinism",
      why: "DashStack curve noise, radius-3 blur ties, SDS glass edges, and bleed outside the frame",
    },
    {
      id: "ours",
      pixels: 2933,
      about: "Scattered sub-pixel diffs",
      why: "±1 level, out of 1.04 billion pixels",
    },
  ],
  footnote:
    "2 px fail the visual parity check. Not counted: Apple emoji and saved text layout on 62 screens, which the file alone can't reproduce.",
  report: {
    label: "Full 6-suite report on GitHub →",
    // GitHub's anchor for the README heading "Figma Render Parity (`v1.2.0`)".
    href: `${DESIGN_GITHUB_URL}#figma-render-parity-v120`,
  },
} as const;

export const DESIGN_FORMAT = {
  title: "Design changes,",
  titleMuted: "reviewed like code.",
  body: "An .akd file is plain text, with Git diffs and three-way merges built in. A .fig file converts to it and back without loss, as Material 3 does with all 91,485 of its nodes.",
  diffLabel: "Diff that changes a status from In review to Approved",
  before: [{ indent: 0, parts: ['slot "state" {'] }] as readonly CodeLine[],
  removed: [
    { indent: 1, parts: ['instance "prim::StateWaiting"', 'id="plan.pane.hotfix.state" {'] },
    { indent: 2, parts: ['override "prim.state-pill.waiting.label"', 'text="In review"'] },
  ] as readonly CodeLine[],
  added: [
    { indent: 1, parts: ['instance "prim::StateRunning"', 'id="plan.pane.hotfix.state" {'] },
    { indent: 2, parts: ['override "prim.state-pill.running.label"', 'text="Approved"'] },
  ] as readonly CodeLine[],
  after: [
    { indent: 1, parts: ["}"] },
    { indent: 0, parts: ["}"] },
  ] as readonly CodeLine[],
  beforeAlt: "Rendered card before the change: Fallback marker, In review",
  afterAlt: "Rendered card after the change: Fallback marker, Approved",
} as const;

export const DESIGN_MCP = {
  title: ["A Figma MCP server", "that only reads."],
  body: "It gives your agent screenshots, layout, tokens and diffs, without write access or a Figma account.",
  command: "akort-design mcp",
} as const;

export const DESIGN_INSTALL = {
  title: "Install",
  titleName: "akort-design",
  copy: {
    idle: "Copy",
    copied: "Copied",
    failed: "Press Ctrl+C",
    copiedAnnounce: "Copied to clipboard",
    failedAnnounce: "Copy failed. The text is selected; press Ctrl+C or Cmd+C to copy it.",
  },
  rows: [
    { name: "Cargo", command: "cargo install akort-design --locked" },
    { name: "Cargo, prebuilt", command: "cargo binstall akort-design" },
    { name: "Homebrew", command: "brew install akort-org/tap/akort-design" },
    { name: "Arch Linux", command: "yay -S akort-design-bin" },
    { name: "Nix", command: "nix run github:akort-org/akort-design" },
    { name: "Shell script", command: `curl -fsSL ${INSTALL_SCRIPT} | sh` },
    {
      name: "Debian, Fedora",
      link: { text: ".deb and .rpm on GitHub Releases", href: `${DESIGN_GITHUB_URL}/releases` },
    },
  ] as readonly InstallRow[],
  openLabel: "Open",
  library: [
    { indent: 0, parts: ["use akort_design::prelude::*;"] },
    { indent: 0, parts: ['let engine = DesignEngine::new(".")?;'] },
    {
      indent: 0,
      parts: ["let picture = engine.render(", '"app.fig", Some("1:2"), ', "&RenderRequest::default())?;"],
    },
    { indent: 0, parts: ['std::fs::write("app.png", ', "&picture.output.png_bytes)?;"] },
  ] as readonly CodeLine[],
  limits:
    "Figma's noise and texture grain depends on the graphics card, so 1.2.0 matches one card's grain. Strong glass reflections and progressive blurs above 256 px are approximate, and files over 100,000 nodes aren't supported yet. It always tells you when it meets one.",
} as const;

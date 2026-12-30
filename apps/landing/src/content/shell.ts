import { DOCS_HREF } from "../docs/pages";
import type { RoutePath } from "../routes";
import { DESIGN_GITHUB_URL, GITHUB_URL } from "./en";

export const SHELL_COPY = {
  skipToContent: "Skip to content",
  brandHomeLabel: "Akort home",
  primaryNavLabel: "Primary",
  mobileNavLabel: "Mobile navigation",
  openMenuLabel: "Open navigation menu",
  closeMenuLabel: "Close navigation menu",
  design: { href: "/design", label: "Design" },
  cta: { label: "Get Akort" },
  footerNavLabel: "Project links",
} as const;

interface ShellLink {
  readonly href: string;
  readonly label: string;
}

interface PageShell {
  readonly brandHref: string;
  /** Sections of the page itself, before the divider. */
  readonly nav: readonly ShellLink[];
  readonly github: ShellLink & { readonly ariaLabel: string };
  readonly ctaHref: string;
  readonly footer: {
    readonly notes: readonly { readonly label: string; readonly license?: ShellLink }[];
    readonly links: readonly ShellLink[];
  };
}

const AKORT_NOTE = {
  label: "Akort",
  license: { label: "AGPL-3.0", href: `${GITHUB_URL}/blob/main/LICENSE` },
} as const;

const PAGE_SHELL: Record<"/" | "/design", PageShell> = {
  "/": {
    brandHref: "#top",
    nav: [
      { href: "#mission", label: "Mission" },
      { href: "#routing", label: "Routing" },
      { href: "#economics", label: "Economics" },
      { href: "#install", label: "Install" },
    ],
    github: { href: GITHUB_URL, label: "GitHub", ariaLabel: "Akort on GitHub" },
    ctaHref: "#install",
    footer: {
      notes: [AKORT_NOTE],
      links: [
        { href: GITHUB_URL, label: "GitHub" },
        { href: `${GITHUB_URL}/releases`, label: "Releases" },
      ],
    },
  },
  "/design": {
    brandHref: "/",
    nav: [
      { href: "#parity", label: "Parity" },
      { href: "#format", label: "Format" },
      { href: DOCS_HREF, label: "Docs" },
      { href: "#install", label: "Install" },
    ],
    github: { href: DESIGN_GITHUB_URL, label: "GitHub", ariaLabel: "akort-design on GitHub" },
    ctaHref: "/#install",
    footer: {
      notes: [
        { label: "akort-design", license: { label: "MIT", href: `${DESIGN_GITHUB_URL}/blob/main/LICENSE` } },
        AKORT_NOTE,
        { label: "This page was designed in .akd" },
      ],
      links: [
        { href: DOCS_HREF, label: "Docs" },
        { href: DESIGN_GITHUB_URL, label: "GitHub" },
        { href: "https://crates.io/crates/akort-design", label: "crates.io" },
        { href: "https://docs.rs/akort-design", label: "docs.rs" },
        { href: `${DESIGN_GITHUB_URL}/releases`, label: "Releases" },
      ],
    },
  },
};

// The docs keep the bar of /design; its sections are on another page from there.
const DOCS_SHELL: PageShell = {
  ...PAGE_SHELL["/design"],
  nav: PAGE_SHELL["/design"].nav.map((item) =>
    item.href.startsWith("#") ? { ...item, href: `/design${item.href}` } : item,
  ),
};

export function getPageShell(route: RoutePath): PageShell {
  return route === "/" || route === "/design" ? PAGE_SHELL[route] : DOCS_SHELL;
}

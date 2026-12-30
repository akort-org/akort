import { DOC_PAGES, type DocPath } from "./docs/pages";

export type RoutePath = "/" | "/design" | DocPath;

export interface RouteHead {
  readonly title: string;
  readonly description: string;
  readonly url: string;
  readonly socialTitle: string;
  readonly socialDescription: string;
  readonly image: string;
  readonly imageAlt: string;
}

const DESIGN_IMAGE = {
  image: "https://akort.dev/design/og.png",
  imageAlt: "Render Figma files. Without Figma. An app screen rendered by akort-design.",
} as const;

const DOC_HEADS = Object.fromEntries(
  DOC_PAGES.map(({ path, title, description }) => [
    path,
    {
      title,
      description,
      url: `https://akort.dev${path}`,
      socialTitle: title,
      socialDescription: description,
      ...DESIGN_IMAGE,
    },
  ]),
) as Record<DocPath, RouteHead>;

// The "/" entry must equal the tags in index.html; routes.test.ts checks it.
export const ROUTE_HEAD: Record<RoutePath, RouteHead> = {
  "/": {
    title: "Akort · Write higher-quality software, cheaper and faster",
    description:
      "Write higher-quality software, cheaper and faster. Akort turns one coding mission into parallel scoped agents with cross-family reviews, small role-routed contexts, and file-locked Plan DAGs.",
    url: "https://akort.dev/",
    socialTitle: "Akort · Write higher-quality software, cheaper and faster",
    socialDescription:
      "Parallel scoped coding agents — enforced cross-family reviews for quality, small role-routed contexts for cost, and file-locked Plan DAGs for speed. Open source, AGPL-3.0.",
    image: "https://akort.dev/og-banner.png",
    imageAlt:
      "Akort: Write higher-quality software. Cheaper, and faster. The Akort desktop app showing a Plan DAG and multi-agent coding workspace.",
  },
  "/design": {
    title: "akort-design · Render Figma files without Figma",
    description:
      "A Rust command line tool and library that turns .fig files into PNG or SVG, and keeps designs as text in Git.",
    url: "https://akort.dev/design",
    socialTitle: "akort-design · Render Figma files without Figma",
    socialDescription:
      "A Rust command line tool and library that turns .fig files into PNG or SVG, and keeps designs as text in Git. Open source, MIT.",
    ...DESIGN_IMAGE,
  },
  ...DOC_HEADS,
};

export const ROUTE_PATHS = Object.keys(ROUTE_HEAD) as RoutePath[];

/** Maps a URL pathname to a page, or null when no page has that path. */
export function matchRoute(pathname: string): RoutePath | null {
  const path = pathname.replace(/\/index\.html$/, "/").replace(/\/+$/, "") || "/";
  return ROUTE_PATHS.find((route) => route === path) ?? null;
}

type MetaTag = readonly [attribute: "name" | "property", key: string, content: string];

export function routeMeta(route: RoutePath): readonly MetaTag[] {
  const head = ROUTE_HEAD[route];
  return [
    ["name", "description", head.description],
    ["property", "og:title", head.socialTitle],
    ["property", "og:description", head.socialDescription],
    ["property", "og:url", head.url],
    ["property", "og:image", head.image],
    ["property", "og:image:alt", head.imageAlt],
    ["name", "twitter:title", head.socialTitle],
    ["name", "twitter:description", head.socialDescription],
    ["name", "twitter:image", head.image],
  ];
}

/** Keeps the head right after a client-side navigation. */
export function applyRouteHead(route: RoutePath): void {
  document.title = ROUTE_HEAD[route].title;
  for (const [attribute, key, content] of routeMeta(route)) {
    document.head.querySelector(`meta[${attribute}="${key}"]`)?.setAttribute("content", content);
  }
  document.head.querySelector('link[rel="canonical"]')?.setAttribute("href", ROUTE_HEAD[route].url);
}

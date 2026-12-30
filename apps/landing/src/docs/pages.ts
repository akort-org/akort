export type DocPath =
  | "/design/docs"
  | "/design/docs/language"
  | "/design/docs/cli"
  | "/design/docs/patterns"
  | "/design/docs/troubleshooting";

export const DOCS_HREF = "/design/docs";

export interface DocPageInfo {
  readonly path: DocPath;
  /** File name in src/content/design-docs. */
  readonly file: string;
  readonly label: string;
  readonly title: string;
  readonly description: string;
}

export const DOC_PAGES: readonly DocPageInfo[] = [
  {
    path: "/design/docs",
    file: "README.md",
    label: "Quickstart",
    title: "akort-design docs · Quickstart",
    description:
      "Write a first design in .akd, check it and render it to PNG. With a cheat sheet for layout, text, fills, tokens and components.",
  },
  {
    path: "/design/docs/language",
    file: "language.md",
    label: "Language",
    title: "The .akd language · akort-design docs",
    description:
      "Reference of the .akd design format: nodes, layout, fills, strokes, effects, text, tokens, components and limits.",
  },
  {
    path: "/design/docs/cli",
    file: "cli.md",
    label: "Command line",
    title: "Command-line reference · akort-design docs",
    description:
      "Every akort-design command and flag: check, build, import, render, diff and the Git tools, with exit codes and the MCP server.",
  },
  {
    path: "/design/docs/patterns",
    file: "patterns.md",
    label: "Patterns",
    title: "Working .akd patterns · akort-design docs",
    description:
      "Complete .akd designs to copy: a card with auto-layout, a multi-file project, light and dark modes, variants and a glass card.",
  },
  {
    path: "/design/docs/troubleshooting",
    file: "troubleshooting.md",
    label: "Troubleshooting",
    title: "Troubleshooting · akort-design docs",
    description:
      "akort-design error messages with their cause and fix: syntax, files and projects, icons, fonts, emoji, limits and Git drivers.",
  },
];

/** Where the web pages show what `akort-design docs <topic>` prints. */
export const DOC_TOPICS: Readonly<Record<string, string>> = {
  quickstart: "/design/docs#quickstart",
  header: "/design/docs/language#file-header",
  nodes: "/design/docs/language#pages-and-nodes",
  layout: "/design/docs/language#layout-and-sizing",
  typography: "/design/docs/language#text",
  paints: "/design/docs/language#fills",
  strokes: "/design/docs/language#strokes",
  effects: "/design/docs/language#effects",
  tokens: "/design/docs/language#tokens-modes-and-styles",
  components: "/design/docs/language#components-variants-and-instances",
  exports: "/design/docs/language#guides-exports-and-annotations",
  cli: "/design/docs/cli",
  check: "/design/docs/cli#check",
  patterns: "/design/docs/patterns",
  troubleshooting: "/design/docs/troubleshooting",
};

export function findDocPage(path: string): DocPageInfo | undefined {
  return DOC_PAGES.find((page) => page.path === path);
}

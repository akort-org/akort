import fs from "node:fs";
import { describe, expect, it } from "vitest";
import { renderPage } from "../prerender";
import { matchRoute, ROUTE_HEAD, ROUTE_PATHS } from "../routes";
import { headingId, parseInline, parseMarkdown } from "./markdown";
import { DOC_PAGES, DOC_TOPICS } from "./pages";

const read = (path: string) => fs.readFileSync(new URL(path, import.meta.url), "utf8");
const template = read("../../index.html");
const source = (file: string) => read(`../content/design-docs/${file}`);
const html = new Map<string, string>();
for (const route of ROUTE_PATHS) html.set(route, await renderPage(template, route));
const page = (path: string) => html.get(path)!;
const headOf = (path: string) => page(path).slice(0, page(path).indexOf("<body>"));
const withoutCode = (markdown: string) => markdown.replace(/^```[\s\S]*?^```$/gm, "");

describe("docs routes", () => {
  it("has the five pages, with and without a final slash", () => {
    expect(DOC_PAGES.map((doc) => doc.path)).toEqual([
      "/design/docs",
      "/design/docs/language",
      "/design/docs/cli",
      "/design/docs/patterns",
      "/design/docs/troubleshooting",
    ]);
    for (const { path } of DOC_PAGES) expect([matchRoute(path), matchRoute(`${path}/`)]).toEqual([path, path]);
    expect(matchRoute("/design/docs/skill")).toBeNull();
  });

  it("gives each page its own title, description and canonical link", () => {
    for (const { path, title, description } of DOC_PAGES) {
      expect(headOf(path)).toContain(`<title>${title}</title>`);
      expect(headOf(path)).toContain(`content="${description}"`);
      expect(headOf(path)).toContain(`<link rel="canonical" href="https://akort.dev${path}" />`);
    }
    const heads = Object.values(ROUTE_HEAD);
    expect(new Set(heads.map((head) => head.title)).size).toBe(heads.length);
    expect(new Set(heads.map((head) => head.description)).size).toBe(heads.length);
  });
});

describe("prerendered docs", () => {
  it.each(DOC_PAGES)("$path has every heading of $file as an anchor", ({ path, file }) => {
    const headings = [...withoutCode(source(file)).matchAll(/^#{2,3} (.+)$/gm)].map((m) => m[1]!);
    expect(headings.length).toBeGreaterThan(5);
    for (const heading of headings) expect(page(path)).toContain(` id="${headingId(heading.replace(/`/g, ""))}"`);
    const ids = [...page(path).matchAll(/ id="([^"]+)"/g)].map((m) => m[1]);
    expect(new Set(ids).size).toBe(ids.length);
  });

  it.each(DOC_PAGES)("$path has a copy button on every code block but plain text", ({ path, file }) => {
    const fences = [...source(file).matchAll(/^```(\w[\w-]*)/gm)].filter((m) => m[1] !== "text");
    expect(page(path).split('aria-label="Copy code:')).toHaveLength(fences.length + 1);
  });

  it("links only to pages and anchors that exist", () => {
    for (const from of ROUTE_PATHS) {
      for (const [, href] of page(from).matchAll(/<a [^>]*?href="([#/][^"]*)"/g)) {
        const url = new URL(href!, `https://akort.dev${from}`);
        const target = matchRoute(url.pathname);
        expect(target, `${href} on ${from}`).not.toBeNull();
        if (url.hash) expect(page(target!), `${href} on ${from}`).toContain(` id="${url.hash.slice(1)}"`);
      }
    }
  });

  it("links CLI topics to the matching part of the pages", () => {
    expect(page("/design/docs")).toContain('<a href="/design/docs/language#effects"><code>effects</code></a>');
    expect(page("/design/docs/language")).toContain(
      '<a href="/design/docs/language#fills"><code>akort-design docs paints</code></a>',
    );
    for (const href of Object.values(DOC_TOPICS)) {
      const url = new URL(href, "https://akort.dev");
      expect(page(url.pathname)).toContain(` id="${url.hash.slice(1) || "main-content"}"`);
    }
  });

  it("shows the terminal tip on the first page only", () => {
    const tip = "(offline, built into the CLI)";
    expect(DOC_PAGES.filter(({ path }) => page(path).includes(tip)).map((doc) => doc.path)).toEqual(["/design/docs"]);
  });

  it("is reachable from the bar, the hero and the footer of /design", () => {
    expect(page("/design").match(/href="\/design\/docs"/g)).toHaveLength(4);
    expect(page("/design/docs/cli")).toMatch(/href="\/design\/docs" class="nav-link" aria-current="page"/);
    expect(page("/design/docs/cli")).toContain('href="/design#parity"');
  });
});

describe("parseMarkdown", () => {
  it("keeps HTML in a document as text", async () => {
    const [node] = parseInline("a <script>alert(1)</script> b");
    expect(node).toEqual({ type: "text", text: "a <script>alert(1)</script> b" });
    expect(page("/design/docs")).toContain("assets/&lt;sha256&gt;.png");
  });

  it("splits table cells outside code only", () => {
    const { intro } = parseMarkdown("# T\n\n| A | B |\n|---|---|\n| `x|y` | p \\| q |");
    expect(intro[0]).toMatchObject({ rows: [[[{ type: "code", text: "x|y" }], [{ type: "text", text: "p | q" }]]] });
  });

  it("numbers repeated headings", () => {
    const { sections } = parseMarkdown("# T\n## Same\n## Same");
    expect(sections.map((section) => section.id)).toEqual(["same", "same-1"]);
  });

  it.each([
    ["> quote", /Unsupported/],
    ["1. ordered", /Unsupported/],
    ["- item\n  - nested", /Unsupported/],
    ["![image](x.png)", /Unsupported/],
    ["<div>", /Unsupported/],
    ["#### deep", /Unsupported/],
    ["[x](javascript:alert)", /link target/],
    ["an `open span", /inline/],
    ["```sh\nls", /without an end/],
    ["| a | b |\n|---|---|\n| c |", /1 of 2 cells/],
  ])("refuses %j", (markdown, message) => {
    expect(() => parseMarkdown(`# T\n\n${markdown}`)).toThrow(message);
  });
});

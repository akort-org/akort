import fs from "node:fs";
import { describe, expect, it } from "vitest";
import { renderPage } from "../prerender";
import { matchRoute, ROUTE_HEAD, ROUTE_PATHS } from "../routes";
import { headingId, parseInline, parseMarkdown } from "./markdown";
import { DOC_PAGES, DOC_TOPICS } from "./pages";
import hashes from "./preview-hashes.json";
import { previewSources, sourcesHash } from "./previewSources";
import { DOC_PREVIEWS, PREVIEW_SCALE, PREVIEW_URL } from "./previews";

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

/** Pixel size from the header of a simple WebP file, lossless or lossy. */
function webpSize(bytes: Buffer): [number, number] {
  const kind = bytes.toString("latin1", 8, 16);
  if (kind === "WEBPVP8L") {
    const bits = bytes.readUInt32LE(21);
    return [(bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1];
  }
  if (kind === "WEBPVP8 ") return [bytes.readUInt16LE(26) & 0x3fff, bytes.readUInt16LE(28) & 0x3fff];
  throw new Error(`Not a simple WebP file: ${kind}`);
}

describe("previews", () => {
  const content = (path: string) => parseMarkdown(source(DOC_PAGES.find((doc) => doc.path === path)!.file));

  it.each(DOC_PREVIEWS)("$entry follows one code block and shows its current source", (preview) => {
    const blocks = content(preview.path).sections.find(({ id }) => id === preview.section)!.blocks;
    expect(blocks.filter((block) => block.type === "code" && block.text.includes(preview.after))).toHaveLength(1);
    const current = sourcesHash(previewSources(content(preview.path), preview));
    expect((hashes as Record<string, string>)[preview.section], "run npm run render:design-docs").toBe(current);
  });

  it.each(DOC_PREVIEWS.flatMap(({ path, images }) => images.map((image) => ({ path, ...image }))))(
    "$file ships at the size the page states",
    ({ path, file, width, height }) => {
      const bytes = fs.readFileSync(new URL(`../../public${PREVIEW_URL}${file}`, import.meta.url));
      expect(webpSize(bytes)).toEqual([width * PREVIEW_SCALE, height * PREVIEW_SCALE]);
      const tag = page(path).match(new RegExp(`<img src="${PREVIEW_URL}${file}"[^>]*>`))?.[0];
      expect(tag).toContain(`width="${width}" height="${height}"`);
    },
  );

  it("shows every preview once and has no unused file", () => {
    const shown = DOC_PAGES.flatMap(({ path }) => [...page(path).matchAll(/<img src="\/design\/docs\/([^"]+)"/g)]);
    const files = DOC_PREVIEWS.flatMap(({ images }) => images.map(({ file }) => file));
    expect(shown.map((match) => match[1]).sort()).toEqual([...files].sort());
    expect(fs.readdirSync(new URL(`../../public${PREVIEW_URL}`, import.meta.url)).sort()).toEqual([...files].sort());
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

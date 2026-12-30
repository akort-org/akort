import fs from "node:fs";
import { describe, expect, it } from "vitest";
import { renderPage } from "./prerender";
import { matchRoute, ROUTE_HEAD } from "./routes";

const template = fs.readFileSync(new URL("../index.html", import.meta.url), "utf8");
const home = await renderPage(template, "/");
const design = await renderPage(template, "/design");
const body = (html: string) => html.slice(html.indexOf("<body>"));
const text = (html: string) =>
  body(html)
    .replace(/<[^>]+>/g, "")
    .replace(/&#x27;/g, "'")
    .replace(/&quot;/g, '"')
    .replace(/&amp;/g, "&")
    .replace(/\s+/g, " ");
const currentLinks = (html: string) => [...html.matchAll(/<a [^>]*aria-current="page"[^>]*>/g)].map((m) => m[0]);

describe("matchRoute", () => {
  it("accepts every spelling of a page and nothing else", () => {
    expect(["/", "/index.html"].map(matchRoute)).toEqual(["/", "/"]);
    expect(["/design", "/design/", "/design/index.html"].map(matchRoute)).toEqual(["/design", "/design", "/design"]);
    expect(["/designs", "/design/plan.webp", "/install.sh"].map(matchRoute)).toEqual([null, null, null]);
  });
});

describe("prerendered head", () => {
  it("leaves the home head as index.html has it", () => {
    expect(home.slice(0, home.indexOf("<body>"))).toBe(template.slice(0, template.indexOf("<body>")));
  });

  it("gives /design its own title, description, canonical and social tags", () => {
    const { title, description, socialDescription } = ROUTE_HEAD["/design"];
    const head = design.slice(0, design.indexOf("<body>"));
    expect(head).toContain(`<title>${title}</title>`);
    expect(head).toContain(`content="${description}"`);
    expect(head).toContain('<link rel="canonical" href="https://akort.dev/design" />');
    expect(head.split(socialDescription)).toHaveLength(3);
    expect(head).toContain("https://akort.dev/design/og.png");
    expect(head).not.toContain("cheaper");
  });

  it("fails when the template lost a tag", async () => {
    await expect(renderPage(template.replace("<!--app-html-->", ""), "/design")).rejects.toThrow(/app-html/);
    await expect(renderPage(template.replace('rel="canonical"', 'rel="x"'), "/design")).rejects.toThrow(/canonical/);
  });
});

describe("navigation", () => {
  it("links Design after the divider on both pages, current only on /design", () => {
    for (const html of [home, design]) {
      expect(html).toMatch(/<span class="nav-divider"[^>]*><\/span><a href="\/design"/);
    }
    expect(currentLinks(home)).toEqual([]);
    expect(currentLinks(design)).toHaveLength(2);
    expect(design).toContain('<a href="/" class="brand-link"');
    expect(design).toContain('href="/#install"');
  });

  it("points every in-page link of both pages at an element that exists", () => {
    for (const html of [home, design]) {
      for (const [, id] of html.matchAll(/<a [^>]*href="#([^"]+)"/g)) expect(html).toContain(`id="${id}"`);
    }
  });
});

describe("/design page", () => {
  it("states the parity result and links to the report", () => {
    const page = text(design);
    expect(page).toContain("100% Figma parity + bugfixes. The bugs were Figma's.");
    for (const figure of ["12,174", "1.04 billion", "2,676", "100.00%", "99.9997%", "9,241 px", "2,933 px", "2 px fail"]) {
      expect(page).toContain(figure);
    }
    expect(design).toContain('href="https://github.com/akort-org/akort-design#figma-render-parity-v120"');
  });

  it("shows the commands, the diff and the footer", () => {
    const page = text(design);
    for (const part of [
      "$ akort-design render",
      "screens/plan.akd -s 2 -o plan.png",
      "$ akort-design mcp",
      "A Figma MCP server that only reads.",
      "An .akd file is plain text, with Git diffs and three-way merges built in.",
      "cargo install akort-design",
      "brew install akort-org/tap/akort-design",
      "yay -S akort-design-bin",
      "packaging/install.sh | sh",
      "use akort_design::prelude::*;",
      "This page was designed in .akd",
    ]) {
      expect(page).toContain(part);
    }
    expect(page).not.toMatch(/same bytes|NVIDIA/i);
    expect(page).not.toMatch(/\b1\.0\b/);
  });

  it("only uses pictures that ship in public/", () => {
    const pictures = [...design.matchAll(/<img [^>]*src="(\/design\/[^"]+)"/g)].map((m) => m[1]!);
    expect(pictures).toHaveLength(3);
    for (const picture of [...pictures, "/design/og.png"]) {
      expect(fs.existsSync(new URL(`../public${picture}`, import.meta.url))).toBe(true);
    }
  });
});

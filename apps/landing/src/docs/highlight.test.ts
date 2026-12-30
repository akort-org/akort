import fs from "node:fs";
import { describe, expect, it } from "vitest";
import { highlight, type TokenType } from "./highlight";
import { parseMarkdown } from "./markdown";
import { DOC_PAGES } from "./pages";

const join = (language: string, text: string) =>
  highlight(language, text)
    .map((token) => (typeof token === "string" ? token : token.text))
    .join("");
const of = (type: TokenType, language: string, text: string) =>
  highlight(language, text).flatMap((token) => (typeof token !== "string" && token.type === type ? [token.text] : []));

describe("highlight .akd", () => {
  it("tells keywords, attributes, strings and values apart", () => {
    const line = 'text "It works" id="t" w=fill size=18 line-height=24px color=$ink fill=#17251d26 // note "x"';
    expect(of("keyword", "akd", line)).toEqual(["text"]);
    expect(of("attribute", "akd", line)).toEqual(["id", "w", "size", "line-height", "color", "fill"]);
    expect(of("string", "akd", line)).toEqual(['"It works"', '"t"']);
    expect(of("number", "akd", line)).toEqual(["18", "24px", "#17251d26"]);
    expect(of("reference", "akd", line)).toEqual(["$ink"]);
    expect(of("comment", "akd", line)).toEqual(['// note "x"']);
  });

  it("reads token names, dotted references, units and modes", () => {
    expect(of("attribute", "akd", "color on.accent = #fff dark=#000")).toEqual(["on.accent", "dark"]);
    expect(of("keyword", "akd", "radius card = 12")).toEqual(["radius"]);
    expect(of("reference", "akd", "color=$theme.on.brand text-style=@theme.label")).toEqual(["$theme.on.brand", "@theme.label"]);
    expect(of("number", "akd-fragment", "cols=[1fr, 80] y=-12 a=0.5 b=140% c=true")).toEqual([
      "1fr", "80", "-12", "0.5", "140%", "true",
    ]);
  });

  it("does not take values, or parts of words, for keywords and numbers", () => {
    expect(of("keyword", "akd", "layout=row|column h=fill icon-check [text, fill]")).toEqual([]);
    expect(of("number", "akd", "button2 v1.2.0 #nothex")).toEqual([]);
    expect(of("comment", "akd", 'docs="https://akort.dev"')).toEqual([]);
  });
});

describe("highlight shell, TOML and text", () => {
  it("marks the program, its command, flags and comments", () => {
    const text = "akort-design --root . render a.akd -o render.png  # draw, check\nakort-design vcs merge a.akd";
    expect(of("command", "sh", text)).toEqual(["akort-design", "render", "akort-design", "vcs", "merge"]);
    expect(of("attribute", "sh", text)).toEqual(["--root", "-o"]);
    expect(of("comment", "sh", text)).toEqual(["# draw, check"]);
    expect(of("command", "bash", "cp photo.png \"assets/$(sha256sum photo.png | cut -d' ' -f1).png\"")).toEqual(["cp"]);
    expect(of("comment", "bash", "echo a#b")).toEqual([]);
  });

  it("marks TOML tables, keys and values", () => {
    const text = '[[targets]]\nname = "card"\n[limits]\nscale = 2 # px';
    expect(of("keyword", "toml", text)).toEqual(["[[targets]]", "[limits]"]);
    expect(of("attribute", "toml", text)).toEqual(["name", "scale"]);
    expect(of("string", "toml", text)).toEqual(['"card"']);
    expect(of("number", "toml", text)).toEqual(["2"]);
  });

  it("leaves output and unknown languages alone", () => {
    expect(highlight("text", 'OK "a" 12')).toEqual(['OK "a" 12']);
    expect(highlight("rust", "let a = 1;")).toEqual(["let a = 1;"]);
  });
});

it.each(DOC_PAGES)("keeps every character of the code in $file, the same each time", ({ file }) => {
  const content = parseMarkdown(fs.readFileSync(new URL(`../content/design-docs/${file}`, import.meta.url), "utf8"));
  for (const block of [content.intro, ...content.sections.map((section) => section.blocks)].flat()) {
    if (block.type !== "code") continue;
    expect(join(block.language, block.text)).toBe(block.text);
    expect(highlight(block.language, block.text)).toEqual(highlight(block.language, block.text));
  }
});

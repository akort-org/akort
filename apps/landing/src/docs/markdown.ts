// The Markdown that the akort-design docs use, and no more: headings, paragraphs, flat lists, tables, fences, and
// inline code, bold and links. Anything else throws, which stops the build instead of showing a page that is wrong.
// The result is data for React to render, so no HTML from a document ever reaches the page as HTML.

export type Inline =
  | { readonly type: "text" | "code"; readonly text: string }
  | { readonly type: "strong"; readonly children: readonly Inline[] }
  | { readonly type: "link"; readonly href: string; readonly children: readonly Inline[] };

export type Block =
  | { readonly type: "heading"; readonly id: string; readonly children: readonly Inline[] }
  | { readonly type: "paragraph"; readonly children: readonly Inline[] }
  | { readonly type: "list"; readonly items: readonly (readonly Inline[])[] }
  | {
      readonly type: "table";
      readonly head: readonly (readonly Inline[])[];
      readonly rows: readonly (readonly (readonly Inline[])[])[];
    }
  | { readonly type: "code"; readonly language: string; readonly file?: string; readonly text: string };

export interface DocSection {
  readonly id: string;
  readonly title: string;
  readonly children: readonly Inline[];
  readonly blocks: readonly Block[];
}

export interface DocContent {
  readonly title: readonly Inline[];
  readonly intro: readonly Block[];
  /** One per `##` heading; `###` headings are blocks inside. */
  readonly sections: readonly DocSection[];
}

const INLINE = /``((?:[^`]|`(?!`))+?)``|`([^`]+)`|\*\*(.+?)\*\*|\[([^\]]+)\]\(([^()\s]+)\)/g;
const DOC_FILE_LINK = /^(README|language|cli|patterns|troubleshooting)\.md(#[\w-]+)?$/;
const FENCE = /^```([\w-]*)(?:\s+file=(\S+))?(?:\s+expect-error=[\w-]+)?$/;
const TABLE_RULE = /^\|(\s*:?-+:?\s*\|)+$/;
const UNSUPPORTED = /^(?:\s|>|\d+[.)]\s|#{4,}\s|[*+]\s|!\[|<[a-zA-Z!/]|-{3,}$|\*{3,}$|={3,}$|~~~)/;

function resolveDocHref(href: string): string {
  if (/^(#|https:\/\/)/.test(href)) return href;
  const docLink = DOC_FILE_LINK.exec(href);
  if (docLink) {
    const base = docLink[1] === "README" ? "/design/docs" : `/design/docs/${docLink[1]}`;
    return `${base}${docLink[2] ?? ""}`;
  }
  throw new Error(`Unsupported link target: ${href}`);
}

export function parseInline(source: string): Inline[] {
  const result: Inline[] = [];
  let end = 0;
  const text = (value: string) => {
    if (value.includes("`") || value.includes("**") || value.includes("](")) {
      throw new Error(`Unsupported inline Markdown: ${source}`);
    }
    if (value) result.push({ type: "text", text: value });
  };
  for (const match of source.matchAll(INLINE)) {
    text(source.slice(end, match.index));
    const [whole, doubleCode, code, strong, label, href] = match;
    if (doubleCode !== undefined) result.push({ type: "code", text: doubleCode.trim() });
    else if (code !== undefined) result.push({ type: "code", text: code });
    else if (strong !== undefined) result.push({ type: "strong", children: parseInline(strong) });
    else if (label !== undefined && href !== undefined) {
      result.push({ type: "link", href: resolveDocHref(href), children: parseInline(label) });
    }
    end = match.index + whole.length;
  }
  text(source.slice(end));
  return result;
}

export function plainText(nodes: readonly Inline[]): string {
  return nodes.map((node) => ("text" in node ? node.text : plainText(node.children))).join("");
}

/** The anchor that GitHub gives a heading, so that links work in both places. */
export function headingId(title: string): string {
  return title
    .toLowerCase()
    .replace(/[^\p{L}\p{N}\s_-]/gu, "")
    .trim()
    .replace(/\s/g, "-");
}

function tableCells(line: string): string[] {
  if (!line.endsWith("|")) throw new Error(`Table row without a closing "|": ${line}`);
  // A "|" inside a code span or after a backslash belongs to the cell.
  const cells = [""];
  let inCode = false;
  for (let i = 1; i < line.length - 1; i++) {
    const char = line[i]!;
    if (char === "\\" && line[i + 1] === "|") {
      cells[cells.length - 1] += "|";
      i++;
    } else if (char === "|" && !inCode) {
      cells.push("");
    } else {
      if (char === "`") inCode = !inCode;
      cells[cells.length - 1] += char;
    }
  }
  return cells.map((cell) => cell.trim());
}

export function parseMarkdown(source: string): DocContent {
  const lines = source.replace(/\r\n/g, "\n").split("\n");
  const ids = new Map<string, number>();
  const uniqueId = (title: string) => {
    const id = headingId(title);
    const count = ids.get(id) ?? 0;
    ids.set(id, count + 1);
    return count === 0 ? id : `${id}-${count}`;
  };

  let title: Inline[] | undefined;
  const intro: Block[] = [];
  const sections: (DocSection & { blocks: Block[] })[] = [];
  let blocks = intro;
  let i = 0;
  const takeWhile = (test: (line: string) => boolean) => {
    const start = i;
    while (i < lines.length && test(lines[i]!)) i++;
    return lines.slice(start, i);
  };

  while (i < lines.length) {
    const line = lines[i]!;
    if (line.trim() === "") {
      i++;
      continue;
    }
    const heading = /^(#{1,3}) (.+)$/.exec(line);
    if (heading) {
      const children = parseInline(heading[2]!);
      const text = plainText(children);
      if (heading[1] === "#") {
        if (title) throw new Error(`Second title: ${line}`);
        title = children;
      } else if (heading[1] === "##") {
        blocks = [];
        sections.push({ id: uniqueId(text), title: text, children, blocks });
      } else {
        blocks.push({ type: "heading", id: uniqueId(text), children });
      }
      i++;
    } else if (line.startsWith("```")) {
      const fence = FENCE.exec(line);
      if (!fence) throw new Error(`Unsupported code fence: ${line}`);
      i++;
      const body = takeWhile((next) => next !== "```");
      if (i >= lines.length) throw new Error(`Code fence without an end: ${line}`);
      i++;
      blocks.push({ type: "code", language: fence[1] || "text", file: fence[2], text: body.join("\n") });
    } else if (line.startsWith("|")) {
      const [head, rule, ...rows] = takeWhile((next) => next.startsWith("|"));
      if (!rule || !TABLE_RULE.test(rule)) throw new Error(`Table without a rule: ${line}`);
      const columns = tableCells(head!).length;
      const cells = (row: string) => {
        const values = tableCells(row);
        if (values.length !== columns) throw new Error(`Table row with ${values.length} of ${columns} cells: ${row}`);
        return values.map(parseInline);
      };
      blocks.push({ type: "table", head: cells(head!), rows: rows.map(cells) });
    } else if (line.startsWith("- ")) {
      const items = takeWhile((next) => next.startsWith("- "));
      blocks.push({ type: "list", items: items.map((item) => parseInline(item.slice(2))) });
    } else if (UNSUPPORTED.test(line)) {
      throw new Error(`Unsupported Markdown: ${line}`);
    } else {
      const text = takeWhile((next) => next.trim() !== "" && !/^(#{1,6} |```|\||- )/.test(next) && !UNSUPPORTED.test(next));
      if (text.length === 0) throw new Error(`Unsupported Markdown: ${line}`);
      blocks.push({ type: "paragraph", children: parseInline(text.join(" ")) });
    }
  }
  if (!title) throw new Error("Document without a title");
  return { title, intro, sections };
}

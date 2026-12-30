import { parseMarkdown, type DocContent } from "./markdown";
import { findDocPage } from "./pages";

// One chunk per document, so the other pages of the site do not carry them.
const files = import.meta.glob<string>("../content/design-docs/*.md", { query: "?raw", import: "default" });
const loaded = new Map<string, DocContent>();

/** Fetches what a page needs before it renders. Pages that are not docs need nothing. */
export async function loadPageContent(path: string): Promise<void> {
  const page = findDocPage(path);
  if (!page || loaded.has(path)) return;
  const load = files[`../content/design-docs/${page.file}`];
  if (!load) throw new Error(`Missing document ${page.file}`);
  loaded.set(path, parseMarkdown(await load()));
}

export function isPageContentLoaded(path: string): boolean {
  return !findDocPage(path) || loaded.has(path);
}

export function getDocContent(path: string): DocContent {
  const content = loaded.get(path);
  if (!content) throw new Error(`${path} rendered before loadPageContent`);
  return content;
}

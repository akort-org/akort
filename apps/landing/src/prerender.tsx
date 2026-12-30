import { renderToString } from "react-dom/server";
import { App } from "./App";
import { loadPageContent } from "./docs/content";
import { ROUTE_HEAD, ROUTE_PATHS, routeMeta, type RoutePath } from "./routes";

export { ROUTE_PATHS };

const APP_PLACEHOLDER = "<!--app-html-->";

function escapeHtml(text: string): string {
  return text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}

function replaceOnce(html: string, pattern: RegExp, value: string, what: string): string {
  if (!pattern.test(html)) throw new Error(`Missing ${what} in the HTML template`);
  // A function, so that "$" in the value is never read as a replacement pattern.
  return html.replace(pattern, (_match, before: string, after: string) => before + value + after);
}

export function render(route: RoutePath): string {
  return renderToString(<App initialRoute={route} />);
}

/** Fills the built index.html with one route's head tags and markup. */
export async function renderPage(template: string, route: RoutePath): Promise<string> {
  await loadPageContent(route);
  const head = ROUTE_HEAD[route];
  let html = replaceOnce(template, /(<title>)[^<]*(<\/title>)/, escapeHtml(head.title), "<title>");
  for (const [attribute, key, content] of routeMeta(route)) {
    const pattern = new RegExp(`(<meta\\s+${attribute}="${key}"\\s+content=")[^"]*(")`);
    html = replaceOnce(html, pattern, escapeHtml(content), `<meta ${attribute}="${key}">`);
  }
  html = replaceOnce(html, /(<link\s+rel="canonical"\s+href=")[^"]*(")/, head.url, "canonical link");
  return replaceOnce(html, new RegExp(`()${APP_PLACEHOLDER}()`), render(route), APP_PLACEHOLDER);
}

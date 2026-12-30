import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const distDir = path.join(rootDir, "dist");
const ssrDir = path.join(rootDir, "dist-ssr");
const ssrEntry = path.join(ssrDir, "prerender.js");

const { ROUTE_PATHS, renderPage } = await import(pathToFileURL(ssrEntry).href);
const template = fs.readFileSync(path.join(distDir, "index.html"), "utf8");

for (const route of ROUTE_PATHS) {
  const outputPath = path.join(distDir, route, "index.html");
  fs.mkdirSync(path.dirname(outputPath), { recursive: true });
  fs.writeFileSync(outputPath, await renderPage(template, route), "utf8");
  console.log(`Prerendered ${path.relative(rootDir, outputPath)}`);
}

fs.rmSync(ssrDir, { recursive: true, force: true });

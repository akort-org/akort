// Refreshes src/content/design-docs from the akort-design repository. Run by hand; the build only reads the copies.
//   node scripts/sync-design-docs.mjs [path/to/akort-design/docs]
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const sourceDir = path.resolve(process.argv[2] ?? path.join(rootDir, "../../../akort-design/docs"));
const targetDir = path.join(rootDir, "src/content/design-docs");
// One file per route in src/docs/pages.ts.
const PAGES = ["README.md", "language.md", "cli.md", "patterns.md", "troubleshooting.md"];
// The agent skill is not a page.
const SKIPPED = ["SKILL.md"];

if (!fs.existsSync(sourceDir)) throw new Error(`No docs folder at ${sourceDir}; pass its path as the argument`);
const found = fs.readdirSync(sourceDir).filter((name) => name.endsWith(".md") && !SKIPPED.includes(name));
const missing = PAGES.filter((name) => !found.includes(name));
const unknown = found.filter((name) => !PAGES.includes(name));
if (missing.length > 0) throw new Error(`Missing in ${sourceDir}: ${missing.join(", ")}`);
if (unknown.length > 0) {
  throw new Error(`No route for ${unknown.join(", ")}: add it to src/docs/pages.ts and to PAGES in this script`);
}

fs.mkdirSync(targetDir, { recursive: true });
for (const name of PAGES) {
  const next = fs.readFileSync(path.join(sourceDir, name));
  const target = path.join(targetDir, name);
  const same = fs.existsSync(target) && fs.readFileSync(target).equals(next);
  if (!same) fs.writeFileSync(target, next);
  console.log(`${same ? "unchanged" : "updated  "} ${name}`);
}

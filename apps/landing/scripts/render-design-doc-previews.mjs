// Draws the examples of the design docs with akort-design into public/design/docs. Run by hand after
// sync-design-docs.mjs; the build only reads the pictures. Needs Node 22.18+ and ImageMagick for WebP.
//   node scripts/render-design-doc-previews.mjs
//   AKORT_DESIGN=path/to/akort-design  OPENPENCIL_FONT_DIRS=path/to/fonts  to use others
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { parseMarkdown } from "../src/docs/markdown.ts";
import { DOC_PAGES } from "../src/docs/pages.ts";
import { DOC_PREVIEWS, PREVIEW_SCALE, PREVIEW_VERSION } from "../src/docs/previews.ts";
import { previewSources, sourcesHash } from "../src/docs/previewSources.ts";

const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const outDir = path.join(rootDir, "public/design/docs");
const engine = process.env.AKORT_DESIGN ?? path.join(os.homedir(), ".local/bin/akort-design");
const fonts = process.env.OPENPENCIL_FONT_DIRS ?? path.resolve(rootDir, "../../../akort-design/assets/fonts");

// Large dithered gradients do not compress without loss.
const MAX_LOSSLESS_BYTES = 100 * 1024;

const run = (command, args, options = {}) =>
  execFileSync(command, args, { encoding: "utf8", timeout: 30_000, stdio: ["ignore", "pipe", "inherit"], ...options });

const version = run(engine, ["--version"]).trim();
if (version !== `akort-design ${PREVIEW_VERSION}`) {
  throw new Error(`${engine} is "${version}", but src/docs/previews.ts says ${PREVIEW_VERSION}`);
}
if (!fs.existsSync(fonts)) throw new Error(`No fonts at ${fonts}`);

const workDir = fs.mkdtempSync(path.join(os.tmpdir(), "design-doc-previews-"));
const hashes = {};
try {
  fs.mkdirSync(outDir, { recursive: true });
  DOC_PREVIEWS.forEach((preview, index) => {
    const { file: document } = DOC_PAGES.find((page) => page.path === preview.path);
    const markdown = fs.readFileSync(path.join(rootDir, "src/content/design-docs", document), "utf8");
    const sources = previewSources(parseMarkdown(markdown), preview);
    const project = path.join(workDir, String(index));
    for (const source of sources) {
      const target = path.join(project, source.file);
      fs.mkdirSync(path.dirname(target), { recursive: true });
      fs.writeFileSync(target, `${source.text}\n`);
    }

    for (const image of preview.images) {
      const png = path.join(project, `${image.file}.png`);
      const args = ["--root", project, "render", preview.entry, "--backend", "cpu", "--scale", String(PREVIEW_SCALE)];
      if (image.node) args.push("--node", image.node);
      if (image.mode) args.push("--mode", image.mode);
      run(engine, [...args, "-o", png], { env: { ...process.env, OPENPENCIL_FONT_DIRS: fonts } });

      const size = run("magick", ["identify", "-format", "%wx%h", png]);
      const expected = `${image.width * PREVIEW_SCALE}x${image.height * PREVIEW_SCALE}`;
      if (size !== expected) throw new Error(`${image.file} is ${size}, but src/docs/previews.ts says ${expected}`);
      const webp = path.join(outDir, image.file);
      const encode = (...settings) => {
        run("magick", [png, "-strip", ...settings, "-define", "webp:method=6", webp]);
        return fs.statSync(webp).size;
      };
      let format = "lossless";
      let bytes = encode("-define", "webp:lossless=true");
      if (bytes > MAX_LOSSLESS_BYTES) {
        format = "quality 94";
        bytes = encode("-quality", "94", "-define", "webp:use-sharp-yuv=1");
      }
      console.log(`${image.file}  ${size}  ${(bytes / 1024).toFixed(1)} KB  ${format}`);
    }
    hashes[preview.section] = sourcesHash(sources);
  });
} finally {
  fs.rmSync(workDir, { recursive: true, force: true });
}

// docs.test.ts compares these with the documents, so that a changed example cannot keep an old picture.
fs.writeFileSync(path.join(rootDir, "src/docs/preview-hashes.json"), `${JSON.stringify(hashes, null, 2)}\n`);

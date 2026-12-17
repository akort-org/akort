// SPDX-License-Identifier: AGPL-3.0-only
// Builds the Chrome MV3 and Firefox WebExtension bundles, icons and manifests, then audits CSP/security invariants.

import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";
import { fileURLToPath } from "node:url";
import esbuild from "esbuild";
import { crc32 } from "./zip.mjs";
import {
  deriveChromeExtensionIdFromKey,
  FIREFOX_EXTENSION_ID,
  NATIVE_HOST_NAME,
  resolveChromeExtensionId,
} from "./native-manifests.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
export const EXTENSION_ROOT = path.resolve(HERE, "..");
const SRC_DIR = path.join(EXTENSION_ROOT, "src");
const DIST_DIR = path.join(EXTENSION_ROOT, "dist");

const SEMVER_PATTERN = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/;
const ICON_SIZES = [16, 48, 128];
const AMBER = [0xe5, 0xa9, 0x3b];
const DARK = [0x1a, 0x14, 0x0a];

export function readExtensionVersion() {
  const pkgPath = path.join(EXTENSION_ROOT, "package.json");
  const pkg = JSON.parse(fs.readFileSync(pkgPath, "utf8"));
  if (typeof pkg.version !== "string" || !SEMVER_PATTERN.test(pkg.version)) {
    throw new Error(`package.json version must be semver, got ${JSON.stringify(pkg.version)}`);
  }
  return pkg.version;
}

function pngChunk(type, data) {
  const typeBytes = Buffer.from(type, "ascii");
  const length = Buffer.alloc(4);
  length.writeUInt32BE(data.length, 0);
  const checksum = Buffer.alloc(4);
  checksum.writeUInt32BE(crc32(Buffer.concat([typeBytes, data])), 0);
  return Buffer.concat([length, typeBytes, data, checksum]);
}

function pointInPolygon(x, y, poly) {
  let inside = false;
  for (let i = 0, j = poly.length - 1; i < poly.length; j = i++) {
    const [xi, yi] = poly[i];
    const [xj, yj] = poly[j];
    if (yi > y !== yj > y && x < ((xj - xi) * (y - yi)) / (yj - yi) + xi) inside = !inside;
  }
  return inside;
}

const A_POLYGONS = [
  [
    [0.5, 0.18],
    [0.17, 0.82],
    [0.29, 0.82],
    [0.5, 0.413],
  ],
  [
    [0.5, 0.18],
    [0.5, 0.413],
    [0.71, 0.82],
    [0.83, 0.82],
  ],
  [
    [0.3, 0.58],
    [0.7, 0.58],
    [0.7, 0.68],
    [0.3, 0.68],
  ],
];

function inRoundedBadge(x, y) {
  const radius = 0.22;
  const cx = Math.min(Math.max(x, radius), 1 - radius);
  const cy = Math.min(Math.max(y, radius), 1 - radius);
  const dx = x - cx;
  const dy = y - cy;
  return dx * dx + dy * dy <= radius * radius;
}

function inAMark(x, y) {
  return A_POLYGONS.some((poly) => pointInPolygon(x, y, poly));
}

export function renderIconPng(size) {
  const samples = size <= 16 ? 8 : 4;
  const rgba = Buffer.alloc(size * size * 4);
  for (let py = 0; py < size; py++) {
    for (let px = 0; px < size; px++) {
      let amberHits = 0;
      let darkHits = 0;
      for (let sy = 0; sy < samples; sy++) {
        for (let sx = 0; sx < samples; sx++) {
          const x = (px + (sx + 0.5) / samples) / size;
          const y = (py + (sy + 0.5) / samples) / size;
          if (!inRoundedBadge(x, y)) continue;
          if (inAMark(x, y)) darkHits++;
          else amberHits++;
        }
      }
      const total = samples * samples;
      const alpha = (amberHits + darkHits) / total;
      if (alpha === 0) continue;
      const idx = (py * size + px) * 4;
      const r = (AMBER[0] * amberHits + DARK[0] * darkHits) / (amberHits + darkHits);
      const g = (AMBER[1] * amberHits + DARK[1] * darkHits) / (amberHits + darkHits);
      const b = (AMBER[2] * amberHits + DARK[2] * darkHits) / (amberHits + darkHits);
      rgba[idx] = Math.round(r);
      rgba[idx + 1] = Math.round(g);
      rgba[idx + 2] = Math.round(b);
      rgba[idx + 3] = Math.round(alpha * 255);
    }
  }
  const raw = Buffer.alloc(size * (1 + size * 4));
  for (let y = 0; y < size; y++) {
    const rowStart = y * (1 + size * 4);
    raw[rowStart] = 0;
    rgba.copy(raw, rowStart + 1, y * size * 4, (y + 1) * size * 4);
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(size, 0);
  ihdr.writeUInt32BE(size, 4);
  ihdr[8] = 8;
  ihdr[9] = 6;
  ihdr[10] = 0;
  ihdr[11] = 0;
  ihdr[12] = 0;
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    pngChunk("IHDR", ihdr),
    pngChunk("IDAT", zlib.deflateSync(raw, { level: 9 })),
    pngChunk("IEND", Buffer.alloc(0)),
  ]);
}

function writeIcons(browserDir) {
  const iconsDir = path.join(browserDir, "icons");
  fs.mkdirSync(iconsDir, { recursive: true });
  for (const size of ICON_SIZES) {
    fs.writeFileSync(path.join(iconsDir, `icon-${size}.png`), renderIconPng(size));
  }
}

async function bundle(entry, outfile, format, target) {
  await esbuild.build({
    entryPoints: [entry],
    outfile,
    bundle: true,
    format,
    platform: "browser",
    target,
    charset: "utf8",
    legalComments: "none",
    logLevel: "silent",
  });
}

function copyPopupAssets(browserDir) {
  for (const name of ["popup.html", "popup.css"]) {
    const src = path.join(SRC_DIR, "popup", name);
    if (!fs.existsSync(src)) throw new Error(`Missing popup asset: ${src}`);
    fs.copyFileSync(src, path.join(browserDir, name));
  }
}

function writeManifest(browser, browserDir, version) {
  const templatePath = path.join(SRC_DIR, "shells", browser, "manifest.template.json");
  if (!fs.existsSync(templatePath)) throw new Error(`Missing manifest template: ${templatePath}`);
  const template = fs.readFileSync(templatePath, "utf8");
  if (!template.includes('"__VERSION__"')) throw new Error(`Manifest template lacks "__VERSION__": ${templatePath}`);
  const manifest = JSON.parse(template.replaceAll('"__VERSION__"', JSON.stringify(version)));
  if (manifest.version !== version) throw new Error(`Manifest version mismatch for ${browser}`);
  fs.writeFileSync(path.join(browserDir, "manifest.json"), `${JSON.stringify(manifest, null, 2)}\n`);
}

const FORBIDDEN_JS_PATTERNS = [
  { label: "eval(", pattern: /\beval\s*\(/ },
  { label: "new Function(", pattern: /\bnew\s+Function\s*\(/ },
  { label: "fetch(", pattern: /\bfetch\s*\(/ },
  { label: "new WebSocket(", pattern: /\bnew\s+WebSocket\s*\(/ },
  { label: "XMLHttpRequest", pattern: /\bXMLHttpRequest\b/ },
  { label: "remote dynamic import", pattern: /\bimport\s*\(\s*["'`]https?:/ },
  { label: "remote importScripts", pattern: /\bimportScripts\s*\(\s*["'`]https?:/ },
  { label: "localhost URL", pattern: /\b(?:localhost|127\.0\.0\.1)(?::\d+)?\b/ },
];

const FORBIDDEN_HTML_PATTERNS = [
  { label: "remote script src", pattern: /<script\b[^>]*\bsrc\s*=\s*["']https?:/i },
  { label: "inline eval", pattern: /\beval\s*\(/ },
  { label: "inline new Function", pattern: /\bnew\s+Function\s*\(/ },
  { label: "localhost URL", pattern: /\b(?:localhost|127\.0\.0\.1)(?::\d+)?\b/ },
  { label: "inline script tag", pattern: /<script\b(?![^>]*\bsrc\s*=)[^>]*>/i },
  { label: "inline style tag", pattern: /<style\b[^>]*>/i },
  { label: "inline event handler", pattern: /\son[a-z]+\s*=/i },
  { label: "inline style attribute", pattern: /\sstyle\s*=/i },
  { label: "external asset URL", pattern: /(?:src|href)\s*=\s*["']https?:\/\//i },
];

function listBuiltFiles(dir) {
  const out = [];
  for (const name of fs.readdirSync(dir).sort()) {
    const full = path.join(dir, name);
    const stat = fs.statSync(full);
    if (stat.isDirectory()) out.push(...listBuiltFiles(full));
    else if (stat.isFile()) out.push(full);
  }
  return out;
}

export function auditBuiltDirectory(browserDir, version, browser = path.basename(browserDir)) {
  const failures = [];
  const manifestPath = path.join(browserDir, "manifest.json");
  if (!fs.existsSync(manifestPath)) throw new Error(`[${browser}] missing manifest.json`);
  const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
  if (manifest.manifest_version !== 3) {
    failures.push(`manifest_version must be 3, got ${JSON.stringify(manifest.manifest_version)}`);
  }
  if (manifest.version !== version) {
    failures.push(`manifest version ${JSON.stringify(manifest.version)} !== package version ${JSON.stringify(version)}`);
  }
  const csp = manifest.content_security_policy?.extension_pages;
  if (csp !== "default-src 'self'") {
    failures.push(`extension_pages CSP must be "default-src 'self'", got ${JSON.stringify(csp)}`);
  }
  if (!Array.isArray(manifest.permissions) || !manifest.permissions.includes("nativeMessaging")) {
    failures.push('manifest permissions must include "nativeMessaging"');
  }
  if (manifest.background?.service_worker === undefined && manifest.background?.scripts === undefined) {
    failures.push("manifest background is missing service_worker/scripts");
  }
  if (Array.isArray(manifest.content_scripts)) {
    for (const contentScript of manifest.content_scripts) {
      const matches = contentScript?.matches;
      if (!Array.isArray(matches) || matches.length === 0) {
        failures.push("content_scripts matches must be a non-empty array");
        continue;
      }
      for (const match of matches) {
        if (match === "<all_urls>" || (typeof match === "string" && /^file:\/\//i.test(match))) {
          failures.push(`content_scripts match ${JSON.stringify(match)} is too broad`);
        }
      }
    }
  }
  if (browser === "chrome") {
    if (typeof manifest.key !== "string" || manifest.key.length === 0) {
      failures.push("Chrome manifest is missing pinned key");
    } else {
      let derivedId = null;
      try {
        derivedId = deriveChromeExtensionIdFromKey(manifest.key);
      } catch (error) {
        failures.push(`Chrome manifest key is invalid: ${error instanceof Error ? error.message : String(error)}`);
      }
      let expectedId = null;
      try {
        expectedId = resolveChromeExtensionId();
      } catch (error) {
        failures.push(`invalid expected Chrome extension ID: ${error instanceof Error ? error.message : String(error)}`);
      }
      if (derivedId !== null && expectedId !== null && derivedId !== expectedId) {
        failures.push(`Chrome manifest key derives ID ${derivedId}, expected ${expectedId}`);
      }
    }
  }
  if (browser === "firefox") {
    const geckoId = manifest.browser_specific_settings?.gecko?.id;
    if (geckoId !== FIREFOX_EXTENSION_ID) {
      failures.push(`Firefox gecko id must be ${JSON.stringify(FIREFOX_EXTENSION_ID)}, got ${JSON.stringify(geckoId)}`);
    }
    const required = manifest.browser_specific_settings?.gecko?.data_collection_permissions?.required;
    if (!Array.isArray(required) || !required.includes("none")) {
      failures.push('Firefox data_collection_permissions.required must include "none"');
    }
  }
  for (const file of listBuiltFiles(browserDir)) {
    const rel = path.relative(browserDir, file).split(path.sep).join("/");
    const text = fs.readFileSync(file, "utf8");
    const patterns = file.endsWith(".js") ? FORBIDDEN_JS_PATTERNS : file.endsWith(".html") ? FORBIDDEN_HTML_PATTERNS : [];
    for (const { label, pattern } of patterns) {
      if (pattern.test(text)) failures.push(`${rel}: forbidden ${label}`);
    }
    if (file.endsWith(".html")) {
      const cspMeta = /<meta\b[^>]*http-equiv=["']Content-Security-Policy["'][^>]*>/i.exec(text);
      if (cspMeta && !/default-src\s+'self'/.test(cspMeta[0])) {
        failures.push(`${rel}: CSP meta must restrict to default-src 'self'`);
      }
    }
  }
  if (failures.length > 0) {
    throw new Error(`Static audit failed for ${browser}:\n- ${failures.join("\n- ")}`);
  }
  return { browser, hostName: NATIVE_HOST_NAME, manifestVersion: manifest.manifest_version };
}

export async function buildAll(options = {}) {
  const outDir = options.outDir ?? DIST_DIR;
  const version = readExtensionVersion();
  const targets = [
    {
      browser: "chrome",
      target: ["chrome120"],
      background: ["shells/chrome/background.ts", "background.js", "esm"],
    },
    {
      browser: "firefox",
      target: ["firefox128"],
      background: ["shells/firefox/background.ts", "background.js", "esm"],
    },
  ];
  fs.mkdirSync(outDir, { recursive: true });
  const results = [];
  for (const { browser, target, background } of targets) {
    const browserDir = path.join(outDir, browser);
    fs.rmSync(browserDir, { recursive: true, force: true });
    fs.mkdirSync(browserDir, { recursive: true });

    await bundle(path.join(SRC_DIR, background[0]), path.join(browserDir, background[1]), background[2], target);
    await bundle(path.join(SRC_DIR, "content/content-script.ts"), path.join(browserDir, "content.js"), "iife", target);
    await bundle(path.join(SRC_DIR, "popup/popup.ts"), path.join(browserDir, "popup.js"), "esm", target);
    copyPopupAssets(browserDir);
    writeIcons(browserDir);
    writeManifest(browser, browserDir, version);

    results.push(auditBuiltDirectory(browserDir, version, browser));
  }
  return { version, targets: results };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    const result = await buildAll();
    console.log(`Built Akort browser extension ${result.version}: ${result.targets.map((t) => t.browser).join(", ")}`);
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  }
}

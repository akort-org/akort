// SPDX-License-Identifier: AGPL-3.0-only
import { beforeAll, describe, expect, it } from "vitest";
import { spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

const EXTENSION_ROOT = path.resolve(import.meta.dirname, "..");
const DIST_DIR = path.join(EXTENSION_ROOT, "dist");
const PACKAGES_DIR = path.join(DIST_DIR, "packages");
const PACKAGE_SCRIPT = path.join(EXTENSION_ROOT, "scripts", "package.mjs");

interface PackageManifestArtifact {
  path: string;
  sha256: string;
  size_bytes: number;
}

interface PackageManifest {
  version: string;
  native_host_name: string;
  chrome_extension_id: string;
  firefox_extension_id: string;
  artifacts: {
    chrome_mv3_zip: PackageManifestArtifact;
    firefox_xpi: PackageManifestArtifact;
    native_hosts: Record<string, PackageManifestArtifact>;
  };
}

const readJson = <T>(filePath: string): T => JSON.parse(fs.readFileSync(filePath, "utf8")) as T;

function runPackageScript(): void {
  const result = spawnSync(process.execPath, [PACKAGE_SCRIPT], {
    cwd: EXTENSION_ROOT,
    encoding: "utf8",
  });
  if (result.status !== 0) {
    throw new Error(`package.mjs failed (${String(result.status)}): ${result.stderr || result.stdout}`);
  }
}

function sha256File(filePath: string): string {
  return crypto.createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

function listFilesRecursive(root: string, current = root, out: string[] = []): string[] {
  for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
    const full = path.join(current, entry.name);
    if (entry.isDirectory()) listFilesRecursive(root, full, out);
    else if (entry.isFile()) out.push(path.relative(root, full).split(path.sep).join("/"));
  }
  return out;
}

function readZipEntryNames(buffer: Buffer): string[] {
  const EOCD_SIGNATURE = 0x06054b50;
  const CENTRAL_SIGNATURE = 0x02014b50;
  let eocdOffset = -1;
  for (let offset = buffer.length - 22; offset >= 0; offset -= 1) {
    if (buffer.readUInt32LE(offset) === EOCD_SIGNATURE) {
      eocdOffset = offset;
      break;
    }
  }
  if (eocdOffset < 0) throw new Error("ZIP end-of-central-directory record not found");
  const entryCount = buffer.readUInt16LE(eocdOffset + 10);
  let cursor = buffer.readUInt32LE(eocdOffset + 16);
  const names: string[] = [];
  for (let index = 0; index < entryCount; index += 1) {
    if (buffer.readUInt32LE(cursor) !== CENTRAL_SIGNATURE) {
      throw new Error(`invalid ZIP central directory header at offset ${cursor}`);
    }
    const nameLength = buffer.readUInt16LE(cursor + 28);
    const extraLength = buffer.readUInt16LE(cursor + 30);
    const commentLength = buffer.readUInt16LE(cursor + 32);
    names.push(buffer.subarray(cursor + 46, cursor + 46 + nameLength).toString("utf8"));
    cursor += 46 + nameLength + extraLength + commentLength;
  }
  return names;
}

const EXPECTED_ZIP_ENTRIES = [
  "manifest.json",
  "background.js",
  "content.js",
  "popup.html",
  "popup.css",
  "popup.js",
  "icons/icon-16.png",
  "icons/icon-48.png",
  "icons/icon-128.png",
];

const FORBIDDEN_JS_PATTERNS: Array<[string, RegExp]> = [
  ["eval(", /\beval\s*\(/],
  ["new Function(", /\bnew\s+Function\s*\(/],
  ["fetch(", /\bfetch\s*\(/],
  ["new WebSocket(", /\bnew\s+WebSocket\s*\(/],
  ["XMLHttpRequest", /\bXMLHttpRequest\b/],
];

function remoteUrlsIn(text: string): string[] {
  const matches = text.match(/https?:\/\/[^\s"'<>)]+/g) ?? [];
  return matches.filter((url) => url !== "http://*/*" && url !== "https://*/*");
}

interface NativeHostManifest {
  name: string;
  path: string;
  type: string;
  allowed_origins?: string[];
  allowed_extensions?: string[];
}

const EXPECTED_HOST_PATHS: Record<string, string> = {
  linux: "/usr/local/bin/akort-browser-host",
  macos: "/Applications/Akort.app/Contents/MacOS/akort-browser-host",
  windows: "C:\\Program Files\\Akort\\akort-browser-host.exe",
};

describe("packaged browser extension artifacts", () => {
  const pkg = readJson<{ version: string }>(path.join(EXTENSION_ROOT, "package.json"));
  let manifestRecord: PackageManifest;
  let firstChromeZip: Buffer;
  let firstFirefoxXpi: Buffer;

  beforeAll(() => {
    runPackageScript();
    manifestRecord = readJson<PackageManifest>(path.join(PACKAGES_DIR, "package-manifest.json"));
    firstChromeZip = fs.readFileSync(path.join(PACKAGES_DIR, `akort-browser-extension-chrome-mv3-${pkg.version}.zip`));
    firstFirefoxXpi = fs.readFileSync(path.join(PACKAGES_DIR, `akort-browser-extension-firefox-${pkg.version}.xpi`));
  });

  it("emits built manifests with the package version, strict CSP and no remote or dynamic code", () => {
    for (const browser of ["chrome", "firefox"]) {
      const browserDir = path.join(DIST_DIR, browser);
      const manifest = readJson<{
        version: string;
        content_security_policy?: { extension_pages?: string };
      }>(path.join(browserDir, "manifest.json"));
      expect(manifest.version).toBe(pkg.version);
      expect(manifest.content_security_policy?.extension_pages).toBe("default-src 'self'");
      const manifestText = fs.readFileSync(path.join(browserDir, "manifest.json"), "utf8");
      expect(remoteUrlsIn(manifestText)).toEqual([]);
      for (const file of listFilesRecursive(browserDir)) {
        const full = path.join(browserDir, file);
        const text = fs.readFileSync(full, "utf8");
        if (file.endsWith(".js")) {
          for (const [label, pattern] of FORBIDDEN_JS_PATTERNS) {
            expect(pattern.test(text), `${browser}/${file} contains forbidden ${label}`).toBe(false);
          }
        }
        if (file.endsWith(".js") || file.endsWith(".html") || file.endsWith(".css")) {
          expect(remoteUrlsIn(text), `${browser}/${file} contains a remote URL`).toEqual([]);
        }
      }
    }
  });

  it("emits non-empty ZIP/XPI archives with valid signatures and the complete extension file set", () => {
    const artifacts: Array<[string, Buffer]> = [
      [`akort-browser-extension-chrome-mv3-${pkg.version}.zip`, firstChromeZip],
      [`akort-browser-extension-firefox-${pkg.version}.xpi`, firstFirefoxXpi],
    ];
    for (const [name, buffer] of artifacts) {
      expect(fs.existsSync(path.join(PACKAGES_DIR, name))).toBe(true);
      expect(buffer.length).toBeGreaterThan(0);
      expect(buffer.subarray(0, 4).equals(Buffer.from([0x50, 0x4b, 0x03, 0x04]))).toBe(true);
      const entryNames = readZipEntryNames(buffer);
      for (const expected of EXPECTED_ZIP_ENTRIES) {
        expect(entryNames, `${name} is missing ${expected}`).toContain(expected);
      }
    }
  });

  it("emits all six native host manifests with valid names, stdio type, OS paths and browser bindings", () => {
    for (const platform of ["linux", "macos", "windows"]) {
      for (const browser of ["chrome", "firefox"]) {
        const manifestPath = path.join(PACKAGES_DIR, "native-hosts", platform, browser, "dev.akort.browser_host.json");
        expect(fs.existsSync(manifestPath), `missing ${manifestPath}`).toBe(true);
        const manifest = readJson<NativeHostManifest>(manifestPath);
        expect(manifest.name).toBe("dev.akort.browser_host");
        expect(manifest.type).toBe("stdio");
        expect(manifest.path).toBe(EXPECTED_HOST_PATHS[platform]);
        if (platform === "windows") {
          expect(manifest.path).toMatch(/^[A-Za-z]:\\/);
        } else {
          expect(manifest.path.startsWith("/")).toBe(true);
        }
        if (browser === "chrome") {
          expect(manifest.allowed_origins).toHaveLength(1);
          const origin = manifest.allowed_origins?.[0] ?? "";
          expect(origin).toMatch(/^chrome-extension:\/\/[a-p]{32}\/$/);
          expect(origin).toBe(`chrome-extension://${manifestRecord.chrome_extension_id}/`);
          expect(manifest.allowed_extensions).toBeUndefined();
        } else {
          expect(manifest.allowed_extensions).toEqual(["browser-extension@akort.dev"]);
          expect(manifest.allowed_origins).toBeUndefined();
        }
      }
    }
  });

  it("records matching SHA-256 digests and byte sizes for every emitted package file", () => {
    const manifest = readJson<PackageManifest>(path.join(PACKAGES_DIR, "package-manifest.json"));
    expect(manifest.version).toBe(pkg.version);
    expect(manifest.native_host_name).toBe("dev.akort.browser_host");
    expect(manifest.firefox_extension_id).toBe("browser-extension@akort.dev");
    expect(manifest.chrome_extension_id).toMatch(/^[a-p]{32}$/);

    const recorded = new Map<string, PackageManifestArtifact>();
    recorded.set(manifest.artifacts.chrome_mv3_zip.path, manifest.artifacts.chrome_mv3_zip);
    recorded.set(manifest.artifacts.firefox_xpi.path, manifest.artifacts.firefox_xpi);
    for (const [key, artifact] of Object.entries(manifest.artifacts.native_hosts)) {
      expect(artifact.path).toBe(`native-hosts/${key}/dev.akort.browser_host.json`);
      recorded.set(artifact.path, artifact);
    }
    expect(recorded.size).toBe(8);

    const filesOnDisk = listFilesRecursive(PACKAGES_DIR).filter((file) => file !== "package-manifest.json");
    expect([...filesOnDisk].sort()).toEqual([...recorded.keys()].sort());

    for (const [relativePath, artifact] of recorded) {
      const fullPath = path.join(PACKAGES_DIR, relativePath);
      expect(fs.existsSync(fullPath), `missing artifact ${relativePath}`).toBe(true);
      const stat = fs.statSync(fullPath);
      expect(stat.size, `size mismatch for ${relativePath}`).toBe(artifact.size_bytes);
      expect(sha256File(fullPath), `sha256 mismatch for ${relativePath}`).toBe(artifact.sha256);
    }
  });

  it("produces byte-identical ZIP and XPI archives when packaged twice", () => {
    runPackageScript();
    const secondChromeZip = fs.readFileSync(path.join(PACKAGES_DIR, `akort-browser-extension-chrome-mv3-${pkg.version}.zip`));
    const secondFirefoxXpi = fs.readFileSync(path.join(PACKAGES_DIR, `akort-browser-extension-firefox-${pkg.version}.xpi`));
    expect(secondChromeZip.equals(firstChromeZip)).toBe(true);
    expect(secondFirefoxXpi.equals(firstFirefoxXpi)).toBe(true);
    expect(sha256File(path.join(PACKAGES_DIR, `akort-browser-extension-chrome-mv3-${pkg.version}.zip`))).toBe(
      manifestRecord.artifacts.chrome_mv3_zip.sha256,
    );
    expect(sha256File(path.join(PACKAGES_DIR, `akort-browser-extension-firefox-${pkg.version}.xpi`))).toBe(
      manifestRecord.artifacts.firefox_xpi.sha256,
    );
    // Archive contents become deflated bytes written into the XPI, so the second run's manifest digests stay stable too.
    const secondManifest = readJson<PackageManifest>(path.join(PACKAGES_DIR, "package-manifest.json"));
    expect(secondManifest).toEqual(manifestRecord);
  });
});

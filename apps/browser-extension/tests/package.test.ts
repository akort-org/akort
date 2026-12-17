// SPDX-License-Identifier: AGPL-3.0-only
import { beforeAll, describe, expect, it } from "vitest";
import { spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";

const EXTENSION_ROOT = path.resolve(import.meta.dirname, "..");
const DIST_DIR = path.join(EXTENSION_ROOT, "dist");
const PACKAGES_DIR = path.join(DIST_DIR, "packages");
const PACKAGE_SCRIPT = path.join(EXTENSION_ROOT, "scripts", "package.mjs");
const BUILD_SCRIPT_MODULE = path.join(EXTENSION_ROOT, "scripts", "build.mjs");

const EXPECTED_CHROME_EXTENSION_ID = "dhcbjkppikladebcoffmoffmklanlabh";
const EXPECTED_FIREFOX_EXTENSION_ID = "browser-extension@akort.dev";

interface PackageManifestArtifact {
  path: string;
  sha256: string;
  size_bytes: number;
}

interface InstallLocationEntry {
  browser: string;
  path?: string;
  registry_key?: string;
}

interface PackageManifest {
  version: string;
  native_host_name: string;
  chrome_extension_id: string;
  firefox_extension_id: string;
  install_locations: Record<string, Record<string, InstallLocationEntry[]>>;
  artifacts: {
    chrome_mv3_zip: PackageManifestArtifact;
    firefox_xpi: PackageManifestArtifact;
    native_hosts: Record<string, PackageManifestArtifact>;
  };
}

interface BuildModule {
  buildAll(options?: { outDir?: string }): Promise<{ version: string; targets: Array<{ browser: string }> }>;
  auditBuiltDirectory(browserDir: string, version: string, browser?: string): { browser: string; manifestVersion: number };
  readExtensionVersion(): string;
}

interface NativeHostManifest {
  name: string;
  path: string;
  type: string;
  allowed_origins?: string[];
  allowed_extensions?: string[];
}

interface Manifest {
  version: string;
  key?: string;
  content_security_policy?: { extension_pages?: string };
  browser_specific_settings?: {
    gecko?: {
      id?: string;
      data_collection_permissions?: { required?: string[] };
    };
  };
}

interface BuildAuditModule extends BuildModule {
  EXTENSION_ROOT: string;
}

interface ZipEntry {
  name: string;
  method: number;
  crc32: number;
  compressedSize: number;
  uncompressedSize: number;
  localHeaderOffset: number;
}

const readJson = <T>(filePath: string): T => JSON.parse(fs.readFileSync(filePath, "utf8")) as T;

const { crc32 } = (await import("../scripts/zip.mjs" as string)) as { crc32(bytes: Uint8Array): number };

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

function deriveChromeExtensionIdFromKey(keyBase64: string): string {
  const spki = Buffer.from(keyBase64, "base64");
  const digest = crypto.createHash("sha256").update(spki).digest();
  let id = "";
  for (let index = 0; index < 16; index += 1) {
    const byte = digest[index] ?? 0;
    id += String.fromCharCode(97 + (byte >> 4));
    id += String.fromCharCode(97 + (byte & 0x0f));
  }
  return id;
}

function listFilesRecursive(root: string, current = root, out: string[] = []): string[] {
  for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
    const full = path.join(current, entry.name);
    if (entry.isDirectory()) listFilesRecursive(root, full, out);
    else if (entry.isFile()) out.push(path.relative(root, full).split(path.sep).join("/"));
  }
  return out;
}

function readZipEntries(buffer: Buffer): ZipEntry[] {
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
  const entries: ZipEntry[] = [];
  for (let index = 0; index < entryCount; index += 1) {
    if (buffer.readUInt32LE(cursor) !== CENTRAL_SIGNATURE) {
      throw new Error(`invalid ZIP central directory header at offset ${cursor}`);
    }
    const method = buffer.readUInt16LE(cursor + 10);
    const crc = buffer.readUInt32LE(cursor + 16);
    const compressedSize = buffer.readUInt32LE(cursor + 20);
    const uncompressedSize = buffer.readUInt32LE(cursor + 24);
    const nameLength = buffer.readUInt16LE(cursor + 28);
    const extraLength = buffer.readUInt16LE(cursor + 30);
    const commentLength = buffer.readUInt16LE(cursor + 32);
    const localHeaderOffset = buffer.readUInt32LE(cursor + 42);
    const name = buffer.subarray(cursor + 46, cursor + 46 + nameLength).toString("utf8");
    entries.push({ name, method, crc32: crc, compressedSize, uncompressedSize, localHeaderOffset });
    cursor += 46 + nameLength + extraLength + commentLength;
  }
  return entries;
}

// Parses the local header as well as the central directory so both copies of the CRC32, sizes and method must agree.
function inflateZipEntry(buffer: Buffer, entry: ZipEntry): Buffer {
  const LOCAL_SIGNATURE = 0x04034b50;
  const headerOffset = entry.localHeaderOffset;
  if (buffer.readUInt32LE(headerOffset) !== LOCAL_SIGNATURE) {
    throw new Error(`missing ZIP local file header for ${entry.name}`);
  }
  const localMethod = buffer.readUInt16LE(headerOffset + 8);
  const localCrc = buffer.readUInt32LE(headerOffset + 14);
  const localCompressedSize = buffer.readUInt32LE(headerOffset + 18);
  const localUncompressedSize = buffer.readUInt32LE(headerOffset + 22);
  const localNameLength = buffer.readUInt16LE(headerOffset + 26);
  const localExtraLength = buffer.readUInt16LE(headerOffset + 28);
  const localName = buffer
    .subarray(headerOffset + 30, headerOffset + 30 + localNameLength)
    .toString("utf8");
  expect(localName, `local name for ${entry.name}`).toBe(entry.name);
  expect(localMethod, `local method for ${entry.name}`).toBe(entry.method);
  expect(localCrc, `local crc32 for ${entry.name}`).toBe(entry.crc32);
  expect(localCompressedSize, `local compressed size for ${entry.name}`).toBe(entry.compressedSize);
  expect(localUncompressedSize, `local uncompressed size for ${entry.name}`).toBe(entry.uncompressedSize);

  const bodyOffset = headerOffset + 30 + localNameLength + localExtraLength;
  const body = buffer.subarray(bodyOffset, bodyOffset + entry.compressedSize);
  expect(body.length, `compressed body length for ${entry.name}`).toBe(entry.compressedSize);
  if (entry.method === 0) return body;
  if (entry.method === 8) return zlib.inflateRawSync(body);
  throw new Error(`unsupported ZIP compression method ${String(entry.method)} for ${entry.name}`);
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

  it("emits Chrome and Firefox manifests with pinned key, strict CSP, gecko data collection and no remote or dynamic code", () => {
    const chromeManifest = readJson<Manifest>(path.join(DIST_DIR, "chrome", "manifest.json"));
    const firefoxManifest = readJson<Manifest>(path.join(DIST_DIR, "firefox", "manifest.json"));

    // F378: the pinned Chrome "key" must derive the exact extension ID the native-host manifests allow.
    expect(typeof chromeManifest.key).toBe("string");
    expect(deriveChromeExtensionIdFromKey(chromeManifest.key ?? "")).toBe(EXPECTED_CHROME_EXTENSION_ID);
    expect(manifestRecord.chrome_extension_id).toBe(EXPECTED_CHROME_EXTENSION_ID);

    // F379: Firefox gecko data_collection_permissions.required must include "none".
    expect(firefoxManifest.browser_specific_settings?.gecko?.id).toBe(EXPECTED_FIREFOX_EXTENSION_ID);
    expect(firefoxManifest.browser_specific_settings?.gecko?.data_collection_permissions?.required).toContain("none");

    for (const browser of ["chrome", "firefox"]) {
      const browserDir = path.join(DIST_DIR, browser);
      const manifest = readJson<Manifest>(path.join(browserDir, "manifest.json"));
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

  it("emits ZIP/XPI archives whose local and central headers match, every entry inflates correctly and CRC32 verifies", () => {
    const artifacts: Array<[string, Buffer]> = [
      [`akort-browser-extension-chrome-mv3-${pkg.version}.zip`, firstChromeZip],
      [`akort-browser-extension-firefox-${pkg.version}.xpi`, firstFirefoxXpi],
    ];
    for (const [name, buffer] of artifacts) {
      expect(fs.existsSync(path.join(PACKAGES_DIR, name))).toBe(true);
      expect(buffer.length).toBeGreaterThan(0);
      expect(buffer.subarray(0, 4).equals(Buffer.from([0x50, 0x4b, 0x03, 0x04]))).toBe(true);
      const entries = readZipEntries(buffer);
      const names = entries.map((entry) => entry.name);
      for (const expected of EXPECTED_ZIP_ENTRIES) {
        expect(names, `${name} is missing ${expected}`).toContain(expected);
      }
      expect(names.length).toBe(EXPECTED_ZIP_ENTRIES.length);
      let deflatedCount = 0;
      for (const entry of entries) {
        if (entry.method === 8) deflatedCount += 1;
        const inflated = inflateZipEntry(buffer, entry);
        expect(inflated.length, `${name}:${entry.name} inflated size`).toBe(entry.uncompressedSize);
        expect(crc32(inflated), `${name}:${entry.name} inflated CRC32`).toBe(entry.crc32);
      }
      expect(deflatedCount, `${name} should contain deflated entries`).toBeGreaterThan(0);
    }
  });

  it("emits all six native host manifests with valid names, stdio type, OS paths and the pinned Chrome ID", () => {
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
          expect(manifest.allowed_origins).toEqual([`chrome-extension://${EXPECTED_CHROME_EXTENSION_ID}/`]);
          expect(manifest.allowed_origins).toEqual([`chrome-extension://${manifestRecord.chrome_extension_id}/`]);
          expect(manifest.allowed_extensions).toBeUndefined();
        } else {
          expect(manifest.allowed_extensions).toEqual([EXPECTED_FIREFOX_EXTENSION_ID]);
          expect(manifest.allowed_origins).toBeUndefined();
        }
      }
    }
  });

  it("F386 package-manifest install_locations covers macOS Arc, Linux Chromium and the full browser matrix", () => {
    const locations = manifestRecord.install_locations;
    const findLocation = (platform: string, browser: string): InstallLocationEntry | undefined =>
      locations[platform]?.[browser === "firefox" ? "firefox" : "chrome"]?.find((entry) => entry.browser === browser);

    const macArc = findLocation("macos", "arc");
    expect(macArc?.path).toBe(
      "~/Library/Application Support/Arc/User Data/NativeMessagingHosts/dev.akort.browser_host.json",
    );
    const linuxChromium = findLocation("linux", "chromium");
    expect(linuxChromium?.path).toBe("~/.config/chromium/NativeMessagingHosts/dev.akort.browser_host.json");

    for (const browser of ["chrome", "brave", "edge"]) {
      expect(findLocation("linux", browser)?.path).toBeDefined();
      expect(findLocation("macos", browser)?.path).toBeDefined();
      expect(findLocation("windows", browser)?.registry_key).toBeDefined();
    }
    expect(findLocation("linux", "firefox")?.path).toBe(
      "~/.mozilla/native-messaging-hosts/dev.akort.browser_host.json",
    );
    expect(findLocation("macos", "firefox")?.path).toBe(
      "~/Library/Application Support/Mozilla/NativeMessagingHosts/dev.akort.browser_host.json",
    );
    expect(findLocation("windows", "firefox")?.registry_key).toBe(
      "HKCU\\Software\\Mozilla\\NativeMessagingHosts\\dev.akort.browser_host",
    );
  });

  it("F385 static audit rejects inline script, inline event handler and inline style in built HTML", async () => {
    const buildModule = (await import(BUILD_SCRIPT_MODULE)) as BuildAuditModule;
    const { tempDirectory, removeDirectory } = await import("./fake-host");
    const tempRoot = tempDirectory("audit");
    try {
      await buildModule.buildAll({ outDir: tempRoot });
      const version = buildModule.readExtensionVersion();
      const chromeDir = path.join(tempRoot, "chrome");
      expect(buildModule.auditBuiltDirectory(chromeDir, version, "chrome")).toMatchObject({
        browser: "chrome",
        manifestVersion: 3,
      });

      const cases: Array<[string, string]> = [
        ["inline script", "<script>alert(1)</script>"],
        ["inline event handler", '<button onclick="alert(1)">Click</button>'],
        ["inline style attribute", '<div style="color: red">Styled</div>'],
        ["inline style tag", "<style>.x { color: red; }</style>"],
      ];
      for (const [label, snippet] of cases) {
        const copyDir = path.join(tempRoot, `audit-${label.replace(/\s+/g, "-")}`);
        fs.cpSync(chromeDir, copyDir, { recursive: true });
        const popupPath = path.join(copyDir, "popup.html");
        const original = fs.readFileSync(popupPath, "utf8");
        fs.writeFileSync(popupPath, original.replace("<body>", `<body>${snippet}`));
        expect(() => buildModule.auditBuiltDirectory(copyDir, version, "chrome"), label).toThrow(/Static audit failed/);
      }

      const manifestBroadMatchCases: Array<[string, string]> = [
        ["all urls", "<all_urls>"],
        ["file pattern", "file:///*"],
      ];
      for (const [label, match] of manifestBroadMatchCases) {
        const copyDir = path.join(tempRoot, `audit-manifest-${label.replace(/\s+/g, "-")}`);
        fs.cpSync(chromeDir, copyDir, { recursive: true });
        const manifestPath = path.join(copyDir, "manifest.json");
        const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8")) as {
          content_scripts?: Array<{ matches?: string[] }>;
        };
        manifest.content_scripts![0]!.matches = [match];
        fs.writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
        expect(() => buildModule.auditBuiltDirectory(copyDir, version, "chrome"), label).toThrow(
          /content_scripts match .* is too broad/,
        );
      }
    } finally {
      removeDirectory(tempRoot);
    }
  });

  it("records matching SHA-256 digests and byte sizes for every emitted package file", () => {
    const manifest = readJson<PackageManifest>(path.join(PACKAGES_DIR, "package-manifest.json"));
    expect(manifest.version).toBe(pkg.version);
    expect(manifest.native_host_name).toBe("dev.akort.browser_host");
    expect(manifest.firefox_extension_id).toBe(EXPECTED_FIREFOX_EXTENSION_ID);
    expect(manifest.chrome_extension_id).toBe(EXPECTED_CHROME_EXTENSION_ID);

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

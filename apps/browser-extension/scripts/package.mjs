// SPDX-License-Identifier: AGPL-3.0-only
// Packages built Chrome MV3 and Firefox WebExtension archives and native host manifests with SHA-256 digests.

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { buildAll, EXTENSION_ROOT, readExtensionVersion } from "./build.mjs";
import { createZipFromDirectory } from "./zip.mjs";
import {
  FIREFOX_EXTENSION_ID,
  generateNativeHostManifests,
  INSTALL_LOCATIONS,
  NATIVE_HOST_NAME,
  resolveChromeExtensionId,
} from "./native-manifests.mjs";

const DIST_DIR = path.join(EXTENSION_ROOT, "dist");
const PACKAGES_DIR = path.join(DIST_DIR, "packages");

function sha256File(filePath) {
  return crypto.createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

function artifactRecord(filePath, baseDir) {
  const stat = fs.statSync(filePath);
  return {
    path: path.relative(baseDir, filePath).split(path.sep).join("/"),
    sha256: sha256File(filePath),
    size_bytes: stat.size,
  };
}

export async function packageAll() {
  await buildAll();
  const version = readExtensionVersion();
  const chromeExtensionId = resolveChromeExtensionId();

  fs.rmSync(PACKAGES_DIR, { recursive: true, force: true });
  fs.mkdirSync(PACKAGES_DIR, { recursive: true });

  const chromeZip = path.join(PACKAGES_DIR, `akort-browser-extension-chrome-mv3-${version}.zip`);
  const firefoxXpi = path.join(PACKAGES_DIR, `akort-browser-extension-firefox-${version}.xpi`);
  createZipFromDirectory(path.join(DIST_DIR, "chrome"), chromeZip);
  createZipFromDirectory(path.join(DIST_DIR, "firefox"), firefoxXpi);

  const nativeRoot = path.join(PACKAGES_DIR, "native-hosts");
  generateNativeHostManifests(nativeRoot, { chromeExtensionId });

  const nativeHosts = {};
  for (const platform of ["linux", "macos", "windows"]) {
    for (const browser of ["chrome", "firefox"]) {
      const filePath = path.join(nativeRoot, platform, browser, `${NATIVE_HOST_NAME}.json`);
      nativeHosts[`${platform}/${browser}`] = artifactRecord(filePath, PACKAGES_DIR);
    }
  }

  const manifest = {
    version,
    native_host_name: NATIVE_HOST_NAME,
    chrome_extension_id: chromeExtensionId,
    firefox_extension_id: FIREFOX_EXTENSION_ID,
    artifacts: {
      chrome_mv3_zip: artifactRecord(chromeZip, PACKAGES_DIR),
      firefox_xpi: artifactRecord(firefoxXpi, PACKAGES_DIR),
      native_hosts: nativeHosts,
    },
    install_locations: INSTALL_LOCATIONS,
  };

  const manifestPath = path.join(PACKAGES_DIR, "package-manifest.json");
  fs.writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);

  const summary = [
    artifactRecord(manifestPath, PACKAGES_DIR),
    manifest.artifacts.chrome_mv3_zip,
    manifest.artifacts.firefox_xpi,
    ...Object.values(nativeHosts),
  ];
  for (const entry of summary) {
    console.log(`${entry.path}  ${entry.size_bytes} bytes  sha256:${entry.sha256}`);
  }
  console.log(
    `Packaged Akort browser extension ${version} (${NATIVE_HOST_NAME}, chrome id ${chromeExtensionId}, firefox id ${FIREFOX_EXTENSION_ID})`,
  );
  return manifest;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    await packageAll();
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  }
}

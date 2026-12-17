// SPDX-License-Identifier: AGPL-3.0-only
// Native Messaging host manifests for Chrome/Brave/Edge/Arc and Firefox on Linux, macOS and Windows.

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const PROTOCOL_PATH = path.resolve(HERE, "../src/core/protocol.ts");

function readProtocolConstant(name) {
  const source = fs.readFileSync(PROTOCOL_PATH, "utf8");
  const match = source.match(new RegExp(`export\\s+const\\s+${name}\\s*=\\s*"([^"]+)"`));
  if (!match) throw new Error(`Could not read ${name} from ${PROTOCOL_PATH}`);
  return match[1];
}

export const NATIVE_HOST_NAME = readProtocolConstant("NATIVE_HOST_NAME");
export const FIREFOX_EXTENSION_ID = readProtocolConstant("FIREFOX_EXTENSION_ID");
export const NATIVE_HOST_DESCRIPTION = "Akort native messaging host bridging browser extension to akortd";
export const CHROME_EXTENSION_ID_PATTERN = /^[a-p]{32}$/;
export const CHROME_EXTENSION_ID_SEED = "dev.akort.browser_extension.v1";

export function deriveDefaultChromeExtensionId(seed = CHROME_EXTENSION_ID_SEED) {
  const digest = crypto.createHash("sha256").update(seed, "utf8").digest();
  let id = "";
  for (let i = 0; i < 32; i++) id += String.fromCharCode(97 + (digest[i] % 16));
  return id;
}

export const DEFAULT_CHROME_EXTENSION_ID = deriveDefaultChromeExtensionId();

export const HOST_EXECUTABLE_PATHS = {
  linux: "/usr/local/bin/akort-browser-host",
  macos: "/Applications/Akort.app/Contents/MacOS/akort-browser-host",
  windows: "C:\\Program Files\\Akort\\akort-browser-host.exe",
};

export const PLATFORMS = ["linux", "macos", "windows"];
export const BROWSER_FLAVORS = ["chrome", "firefox"];

// Canonical installer contract consumed by w4c-release-ci.
export const INSTALL_LOCATIONS = {
  linux: {
    chrome: [
      {
        browser: "chrome",
        path: "~/.config/google-chrome/NativeMessagingHosts/dev.akort.browser_host.json",
      },
      {
        browser: "brave",
        path: "~/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/dev.akort.browser_host.json",
      },
      {
        browser: "edge",
        path: "~/.config/microsoft-edge/NativeMessagingHosts/dev.akort.browser_host.json",
      },
    ],
    firefox: [
      {
        browser: "firefox",
        path: "~/.mozilla/native-messaging-hosts/dev.akort.browser_host.json",
      },
    ],
  },
  macos: {
    chrome: [
      {
        browser: "chrome",
        path: "~/Library/Application Support/Google/Chrome/NativeMessagingHosts/dev.akort.browser_host.json",
      },
      {
        browser: "brave",
        path: "~/Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts/dev.akort.browser_host.json",
      },
      {
        browser: "edge",
        path: "~/Library/Application Support/Microsoft Edge/NativeMessagingHosts/dev.akort.browser_host.json",
      },
    ],
    firefox: [
      {
        browser: "firefox",
        path: "~/Library/Application Support/Mozilla/NativeMessagingHosts/dev.akort.browser_host.json",
      },
    ],
  },
  windows: {
    chrome: [
      {
        browser: "chrome",
        registry_key: "HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\dev.akort.browser_host",
      },
      {
        browser: "brave",
        registry_key: "HKCU\\Software\\BraveSoftware\\Brave-Browser\\NativeMessagingHosts\\dev.akort.browser_host",
      },
      {
        browser: "edge",
        registry_key: "HKCU\\Software\\Microsoft\\Edge\\NativeMessagingHosts\\dev.akort.browser_host",
      },
    ],
    firefox: [
      {
        browser: "firefox",
        registry_key: "HKCU\\Software\\Mozilla\\NativeMessagingHosts\\dev.akort.browser_host",
      },
    ],
  },
};

export function resolveChromeExtensionId(explicit) {
  const candidate = explicit ?? process.env.AKORT_CHROME_EXTENSION_ID ?? DEFAULT_CHROME_EXTENSION_ID;
  if (!CHROME_EXTENSION_ID_PATTERN.test(candidate)) {
    throw new Error(
      `Invalid Chrome extension ID ${JSON.stringify(candidate)}: expected 32 characters in a-p (${CHROME_EXTENSION_ID_PATTERN})`,
    );
  }
  return candidate;
}

export function buildNativeHostManifest(platform, browser, options = {}) {
  if (!PLATFORMS.includes(platform)) throw new Error(`Unknown platform: ${platform}`);
  if (!BROWSER_FLAVORS.includes(browser)) throw new Error(`Unknown browser flavor: ${browser}`);
  const manifest = {
    name: NATIVE_HOST_NAME,
    description: NATIVE_HOST_DESCRIPTION,
    path: HOST_EXECUTABLE_PATHS[platform],
    type: "stdio",
  };
  if (browser === "chrome") {
    const extensionId = resolveChromeExtensionId(options.chromeExtensionId);
    manifest.allowed_origins = [`chrome-extension://${extensionId}/`];
  } else {
    const extensionId = options.firefoxExtensionId ?? FIREFOX_EXTENSION_ID;
    if (extensionId !== FIREFOX_EXTENSION_ID) {
      throw new Error(`Unexpected Firefox extension ID: ${JSON.stringify(extensionId)}`);
    }
    manifest.allowed_extensions = [extensionId];
  }
  return manifest;
}

export function generateNativeHostManifests(outRootDir, options = {}) {
  const written = [];
  const manifestJson = {};
  // Validate the Chrome ID even if only Firefox manifests are requested.
  resolveChromeExtensionId(options.chromeExtensionId);
  for (const platform of PLATFORMS) {
    for (const browser of BROWSER_FLAVORS) {
      const dir = path.join(outRootDir, platform, browser);
      fs.mkdirSync(dir, { recursive: true });
      const manifest = buildNativeHostManifest(platform, browser, options);
      const filePath = path.join(dir, `${NATIVE_HOST_NAME}.json`);
      const serialized = `${JSON.stringify(manifest, null, 2)}\n`;
      fs.writeFileSync(filePath, serialized);
      const rel = path.relative(outRootDir, filePath).split(path.sep).join("/");
      written.push(rel);
      manifestJson[`${platform}/${browser}`] = filePath;
    }
  }
  return written;
}

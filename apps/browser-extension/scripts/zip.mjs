// SPDX-License-Identifier: AGPL-3.0-only
// Pure-Node deterministic ZIP creator; no external `zip` binary so every CI runner produces identical archives.

import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";

const LOCAL_FILE_HEADER = 0x04034b50;
const CENTRAL_DIRECTORY_HEADER = 0x02014b50;
const END_OF_CENTRAL_DIRECTORY = 0x06054b50;
const VERSION_NEEDED = 20;
const VERSION_MADE_BY = (3 << 8) | VERSION_NEEDED; // Unix host, so external attrs carry POSIX mode.
const FLAG_UTF8 = 0x0800;
const METHOD_STORED = 0;
const METHOD_DEFLATED = 8;
const DEFAULT_MODE = 0o100644;

// Deterministic DOS timestamp: 1980-01-01 00:00:00 (earliest valid DOS date).
const DOS_TIME = 0x0000;
const DOS_DATE = (0 << 9) | (1 << 5) | 1;

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let i = 0; i < 256; i++) {
    let c = i;
    for (let k = 0; k < 8; k++) c = (c & 1) !== 0 ? (0xedb88320 ^ (c >>> 1)) >>> 0 : c >>> 1;
    table[i] = c >>> 0;
  }
  return table;
})();

export function crc32(bytes) {
  let crc = 0xffffffff;
  for (let i = 0; i < bytes.length; i++) crc = (CRC_TABLE[(crc ^ bytes[i]) & 0xff] ^ (crc >>> 8)) >>> 0;
  return (crc ^ 0xffffffff) >>> 0;
}

function normalizedEntryName(name) {
  const posix = name.replace(/\\/g, "/").replace(/^\/+/, "");
  if (posix.length === 0 || posix.split("/").some((part) => part === ".." || part === "." || part === "")) {
    throw new Error(`Invalid zip entry path: ${JSON.stringify(name)}`);
  }
  return posix;
}

function entryBytes(entry) {
  if (entry.data instanceof Uint8Array) return entry.data;
  if (entry.data instanceof ArrayBuffer) return new Uint8Array(entry.data);
  if (typeof entry.data === "string") return Buffer.from(entry.data, "utf8");
  throw new TypeError(`Zip entry ${JSON.stringify(entry.name)} needs string or Uint8Array data`);
}

export function createZipBuffer(entries) {
  const prepared = entries
    .map((entry) => ({
      name: normalizedEntryName(entry.name),
      data: entryBytes(entry),
      mode: entry.mode ?? DEFAULT_MODE,
    }))
    .sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));

  const seen = new Set();
  const chunks = [];
  const central = [];
  let offset = 0;

  for (const entry of prepared) {
    if (seen.has(entry.name)) throw new Error(`Duplicate zip entry: ${entry.name}`);
    seen.add(entry.name);

    const nameBytes = Buffer.from(entry.name, "utf8");
    const crc = crc32(entry.data);
    const deflated = zlib.deflateRawSync(entry.data, { level: 9 });
    const useDeflate = deflated.length < entry.data.length;
    const body = useDeflate ? deflated : entry.data;
    const method = useDeflate ? METHOD_DEFLATED : METHOD_STORED;

    if (entry.data.length > 0xffffffff || body.length > 0xffffffff || offset > 0xffffffff) {
      throw new Error(`Zip64 sizes are not supported for entry ${entry.name}`);
    }

    const local = Buffer.alloc(30);
    local.writeUInt32LE(LOCAL_FILE_HEADER, 0);
    local.writeUInt16LE(VERSION_NEEDED, 4);
    local.writeUInt16LE(FLAG_UTF8, 6);
    local.writeUInt16LE(method, 8);
    local.writeUInt16LE(DOS_TIME, 10);
    local.writeUInt16LE(DOS_DATE, 12);
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(body.length, 18);
    local.writeUInt32LE(entry.data.length, 22);
    local.writeUInt16LE(nameBytes.length, 26);
    local.writeUInt16LE(0, 28);

    chunks.push(local, nameBytes, body);

    const dir = Buffer.alloc(46);
    dir.writeUInt32LE(CENTRAL_DIRECTORY_HEADER, 0);
    dir.writeUInt16LE(VERSION_MADE_BY, 4);
    dir.writeUInt16LE(VERSION_NEEDED, 6);
    dir.writeUInt16LE(FLAG_UTF8, 8);
    dir.writeUInt16LE(method, 10);
    dir.writeUInt16LE(DOS_TIME, 12);
    dir.writeUInt16LE(DOS_DATE, 14);
    dir.writeUInt32LE(crc, 16);
    dir.writeUInt32LE(body.length, 20);
    dir.writeUInt32LE(entry.data.length, 24);
    dir.writeUInt16LE(nameBytes.length, 28);
    dir.writeUInt16LE(0, 30);
    dir.writeUInt16LE(0, 32);
    dir.writeUInt16LE(0, 34);
    dir.writeUInt16LE(0, 36);
    dir.writeUInt32LE(((entry.mode & 0xffff) << 16) >>> 0, 38);
    dir.writeUInt32LE(offset, 42);
    central.push(dir, nameBytes);

    offset += local.length + nameBytes.length + body.length;
  }

  const centralSize = central.reduce((sum, buf) => sum + buf.length, 0);
  if (prepared.length > 0xffff || offset > 0xffffffff || centralSize > 0xffffffff) {
    throw new Error("Zip64 archives are not supported");
  }

  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(END_OF_CENTRAL_DIRECTORY, 0);
  eocd.writeUInt16LE(0, 4);
  eocd.writeUInt16LE(0, 6);
  eocd.writeUInt16LE(prepared.length, 8);
  eocd.writeUInt16LE(prepared.length, 10);
  eocd.writeUInt32LE(centralSize, 12);
  eocd.writeUInt32LE(offset, 16);
  eocd.writeUInt16LE(0, 20);

  return Buffer.concat([...chunks, ...central, eocd]);
}

function collectFiles(rootDir, dir = rootDir, out = []) {
  const names = fs.readdirSync(dir).sort();
  for (const name of names) {
    const full = path.join(dir, name);
    const stat = fs.lstatSync(full);
    if (stat.isDirectory()) {
      collectFiles(rootDir, full, out);
    } else if (stat.isFile()) {
      const rel = path.relative(rootDir, full).split(path.sep).join("/");
      out.push({ name: rel, data: fs.readFileSync(full), mode: DEFAULT_MODE });
    } else if (stat.isSymbolicLink()) {
      throw new Error(`Symlinks are not supported in zip directories: ${full}`);
    }
  }
  return out;
}

export function createZipFromDirectory(srcDir, outPath, options = {}) {
  const entries = collectFiles(srcDir).filter((entry) => !options.filter || options.filter(entry.name));
  const buffer = createZipBuffer(entries);
  fs.mkdirSync(path.dirname(outPath), { recursive: true });
  fs.writeFileSync(outPath, buffer);
  return buffer;
}

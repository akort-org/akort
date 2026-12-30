import { NAMESPACE_PATTERN, type RevocationEnvelope } from "./types";

const encoder = new TextEncoder();
// DER PKCS#8 prefix for a raw 32-byte Ed25519 private seed.
const PKCS8_ED25519_PREFIX = Uint8Array.from([
  0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
]);

export class SigningError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "SigningError";
  }
}

export function revocationCanonicalString(
  namespace: string,
  environmentId: string,
  deviceId: string,
  issuedAtMs: number,
  nonceB64: string,
): string {
  return `akort-revocation-v2\n${namespace}\n${environmentId}\n${deviceId}\n${issuedAtMs}\n${nonceB64}`;
}

export function base64UrlEncode(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export function base64UrlDecode(text: string): Uint8Array<ArrayBuffer> {
  const standard = text.replace(/-/g, "+").replace(/_/g, "/");
  const padded = standard + "=".repeat((4 - (standard.length % 4)) % 4);
  try {
    return Uint8Array.from(atob(padded), (char) => char.charCodeAt(0));
  } catch {
    throw new SigningError("value is not valid base64url");
  }
}

function hexEncode(bytes: Uint8Array): string {
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function hexDecode(text: string): Uint8Array<ArrayBuffer> {
  const bytes = new Uint8Array(text.length / 2);
  for (let i = 0; i < bytes.length; i += 1) bytes[i] = Number.parseInt(text.slice(i * 2, i * 2 + 2), 16);
  return bytes;
}

function parseKey32(input: string, label: string): Uint8Array<ArrayBuffer> {
  const trimmed = input.trim();
  const isHex = /^[0-9a-fA-F]{64}$/.test(trimmed);
  if (!isHex && !/^[A-Za-z0-9+/_-]{43}=?$/.test(trimmed)) {
    throw new SigningError(`${label} must be exactly 32 bytes (64 hex characters or base64url)`);
  }
  return isHex ? hexDecode(trimmed) : base64UrlDecode(trimmed);
}

export function parseSeed(input: string): Uint8Array<ArrayBuffer> {
  return parseKey32(input, "seed");
}

// A hex public key and a namespace look alike, so the caller must say which one it holds.
export type NamespaceSource = "env_pub" | "namespace";

export async function resolveNamespace(source: NamespaceSource, input: string): Promise<string> {
  if (source === "env_pub") {
    const digest = await crypto.subtle.digest("SHA-256", parseKey32(input, "environment public key"));
    return hexEncode(new Uint8Array(digest));
  }
  const namespace = input.trim().toLowerCase();
  if (!NAMESPACE_PATTERN.test(namespace)) throw new SigningError("namespace must be exactly 64 hex characters");
  return namespace;
}

export interface SignRevocationInput {
  namespace: string;
  environment_id: string;
  device_id: string;
  issued_at_ms?: number;
}

export interface OperatorSigner {
  readonly operatorPubB64: string;
  signRevocation(input: SignRevocationInput): Promise<RevocationEnvelope>;
}

// The seed and key stay in memory only; callers must never persist or transmit the seed.
export async function importOperatorSeed(input: string): Promise<OperatorSigner> {
  const seed = parseSeed(input);
  const pkcs8 = new Uint8Array(PKCS8_ED25519_PREFIX.length + seed.length);
  pkcs8.set(PKCS8_ED25519_PREFIX);
  pkcs8.set(seed, PKCS8_ED25519_PREFIX.length);
  seed.fill(0);
  try {
    const exportable = await crypto.subtle.importKey("pkcs8", pkcs8, { name: "Ed25519" }, true, ["sign"]);
    const jwk = await crypto.subtle.exportKey("jwk", exportable);
    if (typeof jwk.x !== "string") throw new SigningError("could not derive operator public key");
    const privateKey = await crypto.subtle.importKey("pkcs8", pkcs8, { name: "Ed25519" }, false, ["sign"]);
    const operatorPubB64 = jwk.x;
    return {
      operatorPubB64,
      async signRevocation({ namespace, environment_id, device_id, issued_at_ms = Date.now() }) {
        const nonce_b64 = base64UrlEncode(crypto.getRandomValues(new Uint8Array(16)));
        const canonical = revocationCanonicalString(namespace, environment_id, device_id, issued_at_ms, nonce_b64);
        const signature = await crypto.subtle.sign({ name: "Ed25519" }, privateKey, encoder.encode(canonical));
        return {
          environment_id,
          device_id,
          operator_pub_b64: operatorPubB64,
          issued_at_ms,
          nonce_b64,
          signature_b64: base64UrlEncode(new Uint8Array(signature)),
        };
      },
    };
  } catch (error) {
    if (error instanceof SigningError) throw error;
    throw new SigningError("this browser cannot import Ed25519 keys (WebCrypto Ed25519 unsupported)");
  } finally {
    pkcs8.fill(0);
  }
}

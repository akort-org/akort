// SPDX-License-Identifier: AGPL-3.0-only
import {
  ERROR_CODES,
  MAX_FRAME_BYTES,
  ProtocolError,
  validateOrigin,
  type BindingIdentity,
  type BrowserTool,
  type ErrorCode,
  type JsonObject,
  type JsonValue,
  type TabAttachment,
} from "./protocol";
import type {
  BrowserPlatform,
  ConsoleEntry,
  ContentToolRequest,
  LiveTabIdentity,
  NetworkRequestEntry,
} from "./platform";

export const REDACTED_VALUE = "[REDACTED]";

const SENSITIVE_HEADER_PATTERN = /auth|token|secret|cookie|session|api[-_]?key|csrf|xsrf/i;
const CREDENTIAL_VALUE_PATTERN = /^(?:Bearer|Basic|Digest|Token)\s+\S+/i;
const URL_VALUED_HEADERS = new Set(["referer", "referrer", "location"]);
const SENSITIVE_QUERY_PARAMS = new Set([
  "code",
  "id_token",
  "refresh_token",
  "client_secret",
  "jwt",
  "session_id",
  "token",
  "access_token",
  "api_key",
  "apikey",
  "key",
  "secret",
  "auth",
  "password",
  "session",
  "sig",
  "signature",
]);

const MAX_SCREENSHOT_BASE64_BYTES = 900_000;
const MAX_CAPTURE_TOTAL_BASE64_BYTES = 850_000;
const MAX_CAPTURE_FRAMES = 30;
// Chromium caps captureVisibleTab at MAX_CAPTURE_VISIBLE_TAB_CALLS_PER_SECOND = 2.
const MIN_CAPTURE_INTERVAL_MS = 550;
const DEFAULT_CAPTURE_INTERVAL_MS = 600;
const TOP_FRAME_ID = "0";
const MAX_CAPTURE_DURATION_MS = 15_000;
const MAX_SCRIPT_LENGTH = 65_536;
const BLANK_URL = "about:blank";

// `committed` is the live identity a navigate landed on, so the runtime can settle that exact navigation.
export type ToolDispatchResult = { outcome: "ok"; result: JsonValue; committed?: LiveTabIdentity };

export interface ToolDispatchRequest {
  call_id: string;
  tool: BrowserTool;
  arguments: JsonObject;
  binding: BindingIdentity;
  // Daemon-approved origins from the stored BindingRecord, never derived from the incoming frame.
  approvedOrigins?: ReadonlySet<string>;
  expectedDocumentToken?: string;
}

export interface ToolDispatcherDeps {
  platform: BrowserPlatform;
  listManagedTabIds(): string[];
  getTabAttachment(tabId: string): Promise<TabAttachment | null>;
  ensureAkortTabGroup(tabId: string): Promise<{ groupId: string; nativeGroupSupported: boolean }>;
}

export function validateNavigationUrl(rawUrl: string): { url: string; origin: string } {
  const invalid = (reason: string) =>
    new ProtocolError("invalid_binding", `invalid navigation url (${reason}): ${JSON.stringify(rawUrl)}`);
  if (typeof rawUrl !== "string" || rawUrl.trim().length === 0) throw invalid("empty");
  let parsed: URL;
  try {
    parsed = new URL(rawUrl);
  } catch {
    throw invalid("unparseable");
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") throw invalid(`scheme ${parsed.protocol}`);
  if (parsed.username || parsed.password) throw invalid("embedded credentials");
  if (parsed.origin === "null") throw invalid("opaque origin");
  return { url: parsed.href, origin: parsed.origin };
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function redactUrl(rawUrl: string, includeSensitive: boolean): string {
  if (includeSensitive) return rawUrl;
  let parsed: URL;
  try {
    parsed = new URL(rawUrl);
  } catch {
    return redactRawUrlQuery(rawUrl);
  }
  parsed.username = "";
  parsed.password = "";
  const mutableKeys: string[] = [];
  for (const [key] of parsed.searchParams) {
    if (SENSITIVE_QUERY_PARAMS.has(key.toLowerCase())) mutableKeys.push(key);
  }
  for (const key of mutableKeys) parsed.searchParams.set(key, REDACTED_VALUE);
  return parsed.toString();
}

function redactRawUrlQuery(rawUrl: string): string {
  const [beforeQuery = rawUrl, ...rest] = rawUrl.split("?");
  const withoutCredentials = beforeQuery.replace(/\/\/[^/@]*@/, "//");
  if (rest.length === 0) return withoutCredentials;
  const [query, ...tail] = rest.join("?").split("#");
  const redactedQuery = (query ?? "")
    .split("&")
    .map((pair) => {
      const eq = pair.indexOf("=");
      if (eq < 0) return pair;
      const key = pair.slice(0, eq);
      return SENSITIVE_QUERY_PARAMS.has(key.toLowerCase()) ? `${key}=${encodeURIComponent(REDACTED_VALUE)}` : pair;
    })
    .join("&");
  const hash = tail.length > 0 ? `#${tail.join("#")}` : "";
  return `${withoutCredentials}?${redactedQuery}${hash}`;
}

function redactHeaders(headers: Record<string, string>, includeSensitive: boolean): JsonObject {
  const out: JsonObject = {};
  for (const [name, value] of Object.entries(headers)) {
    const sensitive = SENSITIVE_HEADER_PATTERN.test(name) || CREDENTIAL_VALUE_PATTERN.test(value.trim());
    if (!includeSensitive && sensitive) out[name] = REDACTED_VALUE;
    else out[name] = URL_VALUED_HEADERS.has(name.toLowerCase()) ? redactUrl(value, includeSensitive) : value;
  }
  return out;
}

export function redactNetworkRequests(entries: NetworkRequestEntry[], includeSensitive = false): JsonObject[] {
  return entries.map((entry) => {
    const out: JsonObject = {
      request_id: entry.request_id,
      method: entry.method,
      url: redactUrl(entry.url, includeSensitive),
      request_headers: redactHeaders(entry.request_headers, includeSensitive),
      timestamp_ms: entry.timestamp_ms,
      document_id: entry.document_id,
      origin: entry.origin,
    };
    if (entry.status !== undefined) out.status = entry.status;
    if (entry.response_headers !== undefined) {
      out.response_headers = redactHeaders(entry.response_headers, includeSensitive);
    }
    return out;
  });
}

function toJsonValue(value: unknown, binding: BindingIdentity): JsonValue {
  if (value === undefined || value === null) return null;
  if (typeof value === "string" || typeof value === "boolean") return value;
  if (typeof value === "number") {
    if (!Number.isFinite(value)) throw new ProtocolError("internal", "page script returned a non-finite number", binding);
    return value;
  }
  try {
    const encoded = JSON.stringify(value);
    if (encoded === undefined) throw new ProtocolError("internal", "page script result is not JSON", binding);
    return JSON.parse(encoded) as JsonValue;
  } catch (error) {
    if (error instanceof ProtocolError) throw error;
    throw new ProtocolError("internal", "page script result is not JSON-serializable", binding);
  }
}

const assertNotAborted = (signal: AbortSignal, binding: BindingIdentity): void => {
  if (signal.aborted) throw new ProtocolError("stopped", "Call aborted", binding);
};

function badArgs(message: string, binding: BindingIdentity): ProtocolError {
  return new ProtocolError("bad_json", message, binding);
}

function requireStringArg(args: JsonObject, key: string, binding: BindingIdentity, allowEmpty = false): string {
  const value = args[key];
  if (typeof value !== "string" || (!allowEmpty && value.length === 0)) {
    throw badArgs(`"${key}" must be a non-empty string`, binding);
  }
  return value;
}

function optionalLimit(args: JsonObject, binding: BindingIdentity): number | undefined {
  const value = args.limit;
  if (value === undefined) return undefined;
  if (typeof value !== "number" || !Number.isInteger(value) || value < 1 || value > 1000) {
    throw badArgs('"limit" must be an integer between 1 and 1000', binding);
  }
  return value;
}

function boundedIntArg(
  args: JsonObject,
  key: string,
  min: number,
  max: number,
  fallback: number,
  binding: BindingIdentity,
): number {
  const value = args[key];
  if (value === undefined) return fallback;
  if (typeof value !== "number" || !Number.isInteger(value) || value < min || value > max) {
    throw badArgs(`"${key}" must be an integer between ${min} and ${max}`, binding);
  }
  return value;
}

function sameNormalizedOrigin(candidate: string, expected: string): boolean {
  try {
    return validateOrigin(candidate) === expected;
  } catch {
    return false;
  }
}

function isOriginAuthorized(binding: BindingIdentity, approvedOrigins: ReadonlySet<string> | undefined, origin: string): boolean {
  if (binding.external_origin_approval === "denied") return false;
  if (origin === validateOrigin(binding.origin)) return true;
  return binding.external_origin_approval !== "pending" && approvedOrigins?.has(origin) === true;
}

// The daemon owns approval requests (PROTOCOL.md), so the extension only fails closed here.
function assertOriginAuthorized(
  binding: BindingIdentity,
  approvedOrigins: ReadonlySet<string> | undefined,
  origin: string,
  tool: BrowserTool,
): void {
  if (!isOriginAuthorized(binding, approvedOrigins, origin)) {
    throw new ProtocolError("approval_denied", `${tool} to origin ${origin} is not approved`, binding);
  }
}

// tabs_create opens a fresh tab, so only origins the daemon approved (never the frame's claimed origin) may load.
function isNewTabOriginAuthorized(
  binding: BindingIdentity,
  approvedOrigins: ReadonlySet<string> | undefined,
  origin: string,
): boolean {
  return approvedOrigins?.has(origin) === true && isOriginAuthorized(binding, approvedOrigins, origin);
}

function landedOrigin(tab: LiveTabIdentity): string | null {
  try {
    return validateOrigin(tab.origin);
  } catch {
    return null;
  }
}

function assertTopFrame(binding: BindingIdentity, tool: BrowserTool): void {
  if (binding.frame_id !== TOP_FRAME_ID) {
    throw new ProtocolError("approval_denied", `${tool} requires a top-level frame binding`, binding);
  }
}

function tabIdentityToJson(tab: LiveTabIdentity): JsonObject {
  const out: JsonObject = {
    tab_id: tab.tab_id,
    frame_id: tab.frame_id,
    document_id: tab.document_id,
    origin: tab.origin,
    url: tab.url,
  };
  if (tab.title !== undefined) out.title = tab.title;
  return out;
}

interface VerifiedContentResult {
  kind: "result";
  result: JsonValue;
}

interface VerifiedContentError {
  kind: "error";
  code: ErrorCode;
  message: string;
}

function isErrorCode(value: unknown): value is ErrorCode {
  return typeof value === "string" && (ERROR_CODES as readonly string[]).includes(value);
}

function verifyContentResponse(
  raw: unknown,
  callId: string,
  binding: BindingIdentity,
  expectedDocumentToken: string | undefined,
): VerifiedContentResult | VerifiedContentError {
  const bindingOrigin = validateOrigin(binding.origin);
  const mismatch = (reason: string) =>
    new ProtocolError("identity_mismatch", `content tool reply mismatch: ${reason}`, binding);
  if (!isPlainRecord(raw)) throw mismatch("not an object");
  if (raw.call_id !== callId) throw mismatch(`call_id ${JSON.stringify(raw.call_id)}`);
  if (raw.document_id !== binding.document_id) throw mismatch(`document_id ${JSON.stringify(raw.document_id)}`);
  if (expectedDocumentToken !== undefined && raw.document_token !== expectedDocumentToken) throw mismatch("document_token");
  if (typeof raw.origin !== "string" || !sameNormalizedOrigin(raw.origin, bindingOrigin)) {
    throw mismatch(`origin ${JSON.stringify(raw.origin)}`);
  }
  if (raw.type === "TOOL_RESULT") {
    if (!("result" in raw)) throw new ProtocolError("internal", "content tool reply missing result", binding);
    return { kind: "result", result: toJsonValue(raw.result, binding) };
  }
  if (raw.type === "TOOL_ERROR") {
    if (!isErrorCode(raw.code)) throw new ProtocolError("internal", "content tool reply has invalid error code", binding);
    if (typeof raw.message !== "string") throw new ProtocolError("internal", "content tool reply has invalid message", binding);
    return { kind: "error", code: raw.code, message: raw.message };
  }
  throw mismatch(`unexpected type ${JSON.stringify(raw.type)}`);
}

function waitInterval(ms: number, signal: AbortSignal, binding: BindingIdentity): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      reject(new ProtocolError("stopped", "Call aborted", binding));
      return;
    }
    const onAbort = () => {
      clearTimeout(timer);
      reject(new ProtocolError("stopped", "Call aborted", binding));
    };
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

export class ToolDispatcher {
  readonly #deps: ToolDispatcherDeps;

  constructor(deps: ToolDispatcherDeps) {
    this.#deps = deps;
  }

  async dispatch(req: ToolDispatchRequest, signal: AbortSignal): Promise<ToolDispatchResult> {
    const { binding } = req;
    assertNotAborted(signal, binding);
    const outcome = await this.#dispatch(req, signal);
    assertNotAborted(signal, binding);
    return outcome;
  }

  async #dispatch(req: ToolDispatchRequest, signal: AbortSignal): Promise<ToolDispatchResult> {
    const { binding, tool, arguments: args, call_id: callId, approvedOrigins } = req;
    const { platform } = this.#deps;

    switch (tool) {
      case "tabs_context": {
        const managedIds = [...new Set(this.#deps.listManagedTabIds())];
        const tabs: JsonObject[] = [];
        for (const tabId of managedIds) {
          assertNotAborted(signal, binding);
          const identity = await platform.getTabIdentity(tabId);
          assertNotAborted(signal, binding);
          if (identity === null) continue;
          const attachment = await this.#deps.getTabAttachment(tabId);
          assertNotAborted(signal, binding);
          if (attachment === null) continue;
          tabs.push({ ...tabIdentityToJson(identity), attachment });
        }
        return { outcome: "ok", result: { tabs } };
      }

      case "tabs_create": {
        let target: { url: string; origin: string } | null = null;
        if (args.url !== undefined && typeof args.url !== "string") throw badArgs('"url" must be a string', binding);
        if (args.url !== undefined && args.url !== "" && args.url !== BLANK_URL) {
          target = validateNavigationUrl(args.url);
          if (!isNewTabOriginAuthorized(binding, approvedOrigins, target.origin)) {
            throw new ProtocolError("approval_denied", `${tool} to origin ${target.origin} is not approved`, binding);
          }
        }
        assertNotAborted(signal, binding);
        // The tab stays blank until it is inside the Akort group, so no page loads in an unmanaged tab.
        const created = await platform.createTab(BLANK_URL);
        try {
          assertNotAborted(signal, binding);
          const group = await this.#deps.ensureAkortTabGroup(created.tab_id);
          assertNotAborted(signal, binding);
          let tab = created;
          if (target !== null) {
            tab = await platform.navigateTab(created.tab_id, target.url, signal);
            assertNotAborted(signal, binding);
            const landed = landedOrigin(tab);
            if (landed === null || (landed !== target.origin && !isNewTabOriginAuthorized(binding, approvedOrigins, landed))) {
              throw new ProtocolError("approval_denied", "New tab redirected away from the approved origin", binding);
            }
          }
          return {
            outcome: "ok",
            result: {
              ...tabIdentityToJson(tab),
              group_id: group.groupId,
              native_group_supported: group.nativeGroupSupported,
            },
            ...(target !== null ? { committed: tab } : {}),
          };
        } catch (error) {
          await platform.closeTab(created.tab_id).catch(() => undefined);
          throw error;
        }
      }

      case "navigate": {
        assertTopFrame(binding, tool);
        const rawUrl = requireStringArg(args, "url", binding);
        const target = validateNavigationUrl(rawUrl);
        assertOriginAuthorized(binding, approvedOrigins, target.origin, tool);
        assertNotAborted(signal, binding);
        const navigated = await platform.navigateTab(binding.tab_id, target.url, signal);
        assertNotAborted(signal, binding);
        const landed = landedOrigin(navigated);
        if (landed === null || (landed !== target.origin && !isOriginAuthorized(binding, approvedOrigins, landed))) {
          throw new ProtocolError("approval_denied", "Navigation redirected to unapproved origin", binding);
        }
        return { outcome: "ok", result: tabIdentityToJson(navigated), committed: navigated };
      }

      case "resize_window": {
        const width = boundedIntArg(args, "width", 200, 7680, -1, binding);
        const height = boundedIntArg(args, "height", 200, 4320, -1, binding);
        assertNotAborted(signal, binding);
        const resized = await platform.resizeWindow(binding.tab_id, width, height, signal);
        assertNotAborted(signal, binding);
        return { outcome: "ok", result: { width: resized.width, height: resized.height } };
      }

      case "read_page":
      case "find":
      case "get_page_text":
      case "computer":
      case "form_input":
      case "upload_image": {
        const contentRequest: ContentToolRequest = {
          type: "TOOL_EXEC",
          call_id: callId,
          tool,
          arguments: args,
          binding,
          ...(req.expectedDocumentToken !== undefined ? { expected_document_token: req.expectedDocumentToken } : {}),
        };
        assertNotAborted(signal, binding);
        const raw = await platform.sendContentMessage<unknown>(
          binding.tab_id,
          binding.frame_id,
          contentRequest,
          signal,
          binding.document_id,
        );
        assertNotAborted(signal, binding);
        const verified = verifyContentResponse(raw, callId, binding, req.expectedDocumentToken);
        if (verified.kind === "error") throw new ProtocolError(verified.code, verified.message, binding);
        return { outcome: "ok", result: verified.result };
      }

      case "screenshot": {
        assertTopFrame(binding, tool);
        const format = args.format;
        if (format !== undefined && format !== "png" && format !== "jpeg") {
          throw badArgs('"format" must be "png" or "jpeg"', binding);
        }
        const quality = args.quality;
        if (quality !== undefined && (typeof quality !== "number" || !Number.isInteger(quality) || quality < 1 || quality > 100)) {
          throw badArgs('"quality" must be an integer between 1 and 100', binding);
        }
        assertNotAborted(signal, binding);
        const shot = await platform.captureScreenshot(
          binding.tab_id,
          {
            ...(format !== undefined ? { format } : {}),
            ...(quality !== undefined ? { quality: quality as number } : {}),
          },
          signal,
          binding.document_id,
        );
        assertNotAborted(signal, binding);
        if (shot.data_base64.length > MAX_SCREENSHOT_BASE64_BYTES) {
          throw new ProtocolError(
            "frame_too_large",
            `screenshot payload of ${shot.data_base64.length} bytes exceeds ${MAX_FRAME_BYTES} byte frame budget`,
            binding,
          );
        }
        const out: JsonObject = {
          mime_type: shot.mime_type,
          data_base64: shot.data_base64,
        };
        if (shot.width !== undefined) out.width = shot.width;
        if (shot.height !== undefined) out.height = shot.height;
        return { outcome: "ok", result: out };
      }

      case "javascript_tool": {
        const code = args.code;
        if (typeof code !== "string" || code.length === 0 || code.length > MAX_SCRIPT_LENGTH) {
          throw badArgs(`"code" must be a non-empty string of at most ${MAX_SCRIPT_LENGTH} characters`, binding);
        }
        const rawTarget = args.target_origin;
        if (rawTarget !== undefined && typeof rawTarget !== "string") {
          throw badArgs('"target_origin" must be a string', binding);
        }
        const targetOrigin = rawTarget !== undefined ? validateOrigin(rawTarget) : validateOrigin(binding.origin);
        assertOriginAuthorized(binding, approvedOrigins, targetOrigin, tool);
        assertNotAborted(signal, binding);
        const executed = await platform.executePageScript(
          binding.tab_id,
          binding.frame_id,
          binding.document_id,
          code,
          signal,
          binding.binding_id,
        );
        assertNotAborted(signal, binding);
        return { outcome: "ok", result: { result: toJsonValue(executed, binding) } };
      }

      case "read_console_messages": {
        const limit = optionalLimit(args, binding);
        assertNotAborted(signal, binding);
        const entries: ConsoleEntry[] = await platform.getConsoleMessages(binding.tab_id, limit);
        assertNotAborted(signal, binding);
        const bindingOrigin = validateOrigin(binding.origin);
        const messages: JsonObject[] = entries
          .filter((entry) => entry.document_id === binding.document_id && sameNormalizedOrigin(entry.origin, bindingOrigin))
          .map((entry) => ({
            level: entry.level,
            text: entry.text,
            timestamp_ms: entry.timestamp_ms,
            document_id: entry.document_id,
            origin: entry.origin,
          }));
        return { outcome: "ok", result: { messages } };
      }

      case "read_network_requests": {
        const limit = optionalLimit(args, binding);
        const includeSensitive = args.include_sensitive === true;
        if (args.include_sensitive !== undefined && typeof args.include_sensitive !== "boolean") {
          throw badArgs('"include_sensitive" must be a boolean', binding);
        }
        assertNotAborted(signal, binding);
        const entries: NetworkRequestEntry[] = await platform.getNetworkRequests(binding.tab_id, limit);
        assertNotAborted(signal, binding);
        const bindingOrigin = validateOrigin(binding.origin);
        const scoped = entries.filter(
          (entry) => entry.document_id === binding.document_id && sameNormalizedOrigin(entry.origin, bindingOrigin),
        );
        return { outcome: "ok", result: { requests: redactNetworkRequests(scoped, includeSensitive) } };
      }

      case "clip_capture":
      case "gif_capture": {
        assertTopFrame(binding, tool);
        const isGif = tool === "gif_capture";
        const maxFrames = boundedIntArg(args, "max_frames", 1, MAX_CAPTURE_FRAMES, isGif ? 10 : 1, binding);
        const intervalMs = boundedIntArg(args, "interval_ms", MIN_CAPTURE_INTERVAL_MS, 60_000, DEFAULT_CAPTURE_INTERVAL_MS, binding);
        const durationMs = boundedIntArg(args, "duration_ms", 1, MAX_CAPTURE_DURATION_MS, -1, binding);
        const frameCount =
          durationMs === -1 ? maxFrames : Math.min(maxFrames, Math.max(1, Math.floor(durationMs / intervalMs)));
        if (frameCount < 1) throw badArgs("capture must include at least one frame", binding);

        const frames: JsonObject[] = [];
        let totalBase64 = 0;
        for (let index = 0; index < frameCount; index += 1) {
          if (index > 0) await waitInterval(intervalMs, signal, binding);
          assertNotAborted(signal, binding);
          const shot = await platform.captureScreenshot(binding.tab_id, { format: "png" }, signal, binding.document_id);
          assertNotAborted(signal, binding);
          totalBase64 += shot.data_base64.length;
          if (totalBase64 > MAX_CAPTURE_TOTAL_BASE64_BYTES) {
            throw new ProtocolError(
              "frame_too_large",
              `capture payload of ${totalBase64} bytes exceeds ${MAX_CAPTURE_TOTAL_BASE64_BYTES} byte budget`,
              binding,
            );
          }
          const frame: JsonObject = {
            index,
            mime_type: shot.mime_type,
            data_base64: shot.data_base64,
          };
          if (shot.width !== undefined) frame.width = shot.width;
          if (shot.height !== undefined) frame.height = shot.height;
          frames.push(frame);
        }
        return { outcome: "ok", result: { frame_count: frames.length, frames } };
      }

      default: {
        const exhaustive: never = tool;
        throw new ProtocolError("tool_unavailable", `unknown browser tool ${JSON.stringify(exhaustive)}`, binding);
      }
    }
  }
}

export async function dispatchBrowserTool(
  deps: ToolDispatcherDeps,
  req: ToolDispatchRequest,
  signal: AbortSignal,
): Promise<ToolDispatchResult> {
  return new ToolDispatcher(deps).dispatch(req, signal);
}

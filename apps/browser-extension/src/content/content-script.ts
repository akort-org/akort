// SPDX-License-Identifier: AGPL-3.0-only
import type { ContentToolRequest, ContentToolResponse } from "../core/platform";
import {
  validateOrigin,
  type BindingIdentity,
  type BrowserTool,
  type ErrorCode,
  type JsonObject,
  type JsonValue,
} from "../core/protocol";
import { StopBannerController } from "../core/stop-banner";

const MAX_ELEMENTS = 200;
const MAX_FIND_MATCHES = 50;
const MAX_PAGE_TEXT_CHARS = 200_000;
const MAX_UPLOAD_BASE64_CHARS = 900_000;
const MAX_WAIT_MS = 10_000;
const REDACTED_VALUE = "[REDACTED]";
const MAX_CONSOLE_TEXT_CHARS = 2048;
const CONSOLE_LEVELS = ["log", "info", "warn", "error", "debug"] as const;
type ConsoleLevel = (typeof CONSOLE_LEVELS)[number];

function createDocumentToken(): string {
  const cryptoGlobal = (globalThis as { crypto?: { randomUUID?: () => string } }).crypto;
  const uuid = cryptoGlobal?.randomUUID?.();
  if (typeof uuid === "string" && uuid.length > 0) return uuid;
  return `doc-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}-${Math.random().toString(36).slice(2)}`;
}

const documentToken = createDocumentToken();
const activeBindings = new Map<string, BindingIdentity>();
let stopBanner: StopBannerController | null = null;
interface InFlightCall {
  bindingId: string;
  controller: AbortController;
}
const inFlightCalls = new Map<string, InFlightCall>();
interface ConsoleChannelBinding {
  eventName: string;
  listener: (event: Event) => void;
}
interface RecentConsoleEntry {
  level: ConsoleLevel;
  text: string;
  timestamp_ms: number;
  source: "isolated" | "bridge";
  forwarded_at: number;
}
const consoleChannels = new Map<string, ConsoleChannelBinding>();
const recentConsoleEntries: RecentConsoleEntry[] = [];
const CONSOLE_DEDUP_WINDOW_MS = 100;
let initialized = false;
let consoleCaptureInstalled = false;

interface MessageEventLike {
  addListener(listener: (...args: unknown[]) => unknown): void;
}

interface RuntimeMessageLike {
  sendMessage?(message: unknown, callback?: (response: unknown) => void): unknown;
  onMessage?: MessageEventLike;
  lastError?: { message?: string };
}

interface RuntimeGlobal {
  runtime?: RuntimeMessageLike;
}

function runtimeGlobals(): { browser?: RuntimeGlobal; chrome?: RuntimeGlobal } {
  return globalThis as unknown as { browser?: RuntimeGlobal; chrome?: RuntimeGlobal };
}

function runtimeApi(): RuntimeMessageLike | undefined {
  const globals = runtimeGlobals();
  return globals.browser?.runtime ?? globals.chrome?.runtime;
}

function isPromiseLike(value: unknown): value is PromiseLike<unknown> {
  return (
    (typeof value === "object" || typeof value === "function") &&
    value !== null &&
    "then" in value &&
    typeof (value as { then?: unknown }).then === "function"
  );
}

function sendToBackground(message: unknown): void {
  const globals = runtimeGlobals();
  const browserRuntime = globals.browser?.runtime;
  if (browserRuntime?.sendMessage) {
    try {
      // Firefox's Promise API treats a second argument as extensionId, not a callback.
      const result = browserRuntime.sendMessage(message);
      if (isPromiseLike(result)) result.then(undefined, () => undefined);
    } catch {
      // The transport can disappear during navigation; callers treat notifications as best-effort.
    }
    return;
  }
  const chromeRuntime = globals.chrome?.runtime;
  if (!chromeRuntime?.sendMessage) return;
  try {
    const result = chromeRuntime.sendMessage(message, () => undefined);
    if (isPromiseLike(result)) result.then(undefined, () => undefined);
  } catch {
    // The transport can disappear during navigation; callers treat notifications as best-effort.
  }
}

export function liveOrigin(): string {
  if (typeof window === "undefined") return "";
  try {
    return validateOrigin(window.location.origin);
  } catch {
    return "";
  }
}

function isTopFrame(): boolean {
  if (typeof window === "undefined") return true;
  try {
    return window === window.top;
  } catch {
    return false;
  }
}

class ContentToolError extends Error {
  readonly code: ErrorCode;

  constructor(code: ErrorCode, message: string) {
    super(message);
    this.name = "ContentToolError";
    this.code = code;
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function argString(args: JsonObject, key: string): string | undefined {
  const value = args[key];
  return typeof value === "string" ? value : undefined;
}

function argNumber(args: JsonObject, key: string): number | undefined {
  const value = args[key];
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

function argBoolean(args: JsonObject, key: string): boolean | undefined {
  const value = args[key];
  return typeof value === "boolean" ? value : undefined;
}

function requireString(args: JsonObject, key: string): string {
  const value = argString(args, key);
  if (value === undefined || value.length === 0) {
    throw new ContentToolError("bad_json", `"${key}" must be a non-empty string`);
  }
  return value;
}

function assertNotAborted(signal: AbortSignal): void {
  if (signal.aborted) throw new ContentToolError("stopped", "Call aborted");
}

function cssEscape(value: string): string {
  const cssGlobal = (globalThis as unknown as { CSS?: { escape?: (input: string) => string } }).CSS;
  if (cssGlobal?.escape) return cssGlobal.escape(value);
  return value.replace(/[^a-zA-Z0-9_-]/g, (char) => `\\${char}`);
}

function cssAttributeValue(value: string): string {
  return value.replace(/\\/g, "\\\\").replace(/"/g, '\\"').replace(/\n/g, "\\a ");
}

function buildSelector(element: Element): string {
  if (element.id) {
    const byId = `#${cssEscape(element.id)}`;
    try {
      if (document.querySelectorAll(byId).length === 1) return byId;
    } catch {
      // Fall through to the structural path.
    }
  }
  const parts: string[] = [];
  let current: Element | null = element;
  while (current !== null && current !== document.documentElement && parts.length < 8) {
    const tag = current.tagName.toLowerCase();
    if (current.id) {
      parts.unshift(`#${cssEscape(current.id)}`);
      break;
    }
    const parent: Element | null = current.parentElement;
    let part = tag;
    if (parent !== null) {
      const sameTag = Array.from(parent.children).filter((child) => child.tagName === current?.tagName);
      if (sameTag.length > 1) part += `:nth-of-type(${sameTag.indexOf(current) + 1})`;
    }
    parts.unshift(part);
    current = parent;
  }
  return parts.length > 0 ? parts.join(" > ") : element.tagName.toLowerCase();
}

function isVisible(element: Element): boolean {
  let current: Element | null = element;
  while (current !== null) {
    if (current.hasAttribute("hidden")) return false;
    if (typeof window !== "undefined" && typeof window.getComputedStyle === "function") {
      const style = window.getComputedStyle(current);
      if (style.display === "none" || style.visibility === "hidden" || style.visibility === "collapse") return false;
    }
    current = current.parentElement;
  }
  return true;
}

function boundsOf(element: Element): JsonObject {
  const rect = element.getBoundingClientRect();
  return {
    x: Math.round(rect.x),
    y: Math.round(rect.y),
    width: Math.round(rect.width),
    height: Math.round(rect.height),
  };
}

function roleOf(element: Element): string {
  const explicit = element.getAttribute("role");
  if (explicit) return explicit;
  const tag = element.tagName.toLowerCase();
  const type = element instanceof HTMLInputElement ? element.type.toLowerCase() : "";
  if (tag === "a") return element.hasAttribute("href") ? "link" : "generic";
  if (tag === "button" || tag === "summary") return "button";
  if (tag === "select") return "combobox";
  if (tag === "textarea") return "textbox";
  if (tag === "img") return "img";
  if (/^h[1-6]$/.test(tag)) return "heading";
  if (tag === "input") {
    if (type === "checkbox") return "checkbox";
    if (type === "radio") return "radio";
    if (type === "button" || type === "submit" || type === "reset") return "button";
    if (type === "range") return "slider";
    if (type === "number") return "spinbutton";
    if (type === "file") return "button";
    return "textbox";
  }
  return tag;
}

function accessibleName(element: Element): string {
  const ariaLabel = element.getAttribute("aria-label");
  if (ariaLabel && ariaLabel.trim().length > 0) return ariaLabel.trim().slice(0, 200);
  const labelledBy = element.getAttribute("aria-labelledby");
  if (labelledBy) {
    const text = labelledBy
      .split(/\s+/)
      .map((id) => document.getElementById(id)?.textContent ?? "")
      .join(" ")
      .trim();
    if (text.length > 0) return text.slice(0, 200);
  }
  const title = element.getAttribute("title");
  if (title && title.trim().length > 0) return title.trim().slice(0, 200);
  const placeholder = element.getAttribute("placeholder");
  if (placeholder && placeholder.trim().length > 0) return placeholder.trim().slice(0, 200);
  const alt = element.getAttribute("alt");
  if (alt && alt.trim().length > 0) return alt.trim().slice(0, 200);
  const tag = element.tagName.toLowerCase();
  if (tag === "input" || tag === "textarea" || tag === "select") {
    const id = element.id;
    if (id) {
      try {
        const label = document.querySelector(`label[for="${cssAttributeValue(id)}"]`);
        const labelText = label?.textContent?.trim();
        if (labelText) return labelText.slice(0, 200);
      } catch {
        // Ignore selector failures and continue with the remaining name sources.
      }
    }
    const wrapping = element.closest("label")?.textContent?.trim();
    if (wrapping) return wrapping.slice(0, 200);
    if (element instanceof HTMLInputElement && (element.type === "button" || element.type === "submit")) {
      if (element.value) return element.value.trim().slice(0, 200);
    }
    const nameAttr = element.getAttribute("name");
    if (nameAttr) return nameAttr.slice(0, 200);
  }
  const text = element.textContent?.replace(/\s+/g, " ").trim() ?? "";
  return text.slice(0, 200);
}

function describeElement(element: Element): JsonObject {
  const selector = buildSelector(element);
  const tag = element.tagName.toLowerCase();
  const type = element instanceof HTMLInputElement ? element.type.toLowerCase() : undefined;
  const out: JsonObject = {
    tag,
    role: roleOf(element),
    name: accessibleName(element),
    selector,
    ref: selector,
    bounds: boundsOf(element),
  };
  if (type !== undefined) out.type = type;
  if (element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement || element instanceof HTMLSelectElement) {
    out.disabled = element.disabled;
  }
  return out;
}

function interactiveElements(): Element[] {
  const selector = [
    "a[href]",
    "area[href]",
    "button",
    "input:not([type='hidden'])",
    "select",
    "textarea",
    "summary",
    "[contenteditable='']",
    "[contenteditable='true']",
    "[role]",
    "[tabindex]:not([tabindex='-1'])",
    "[onclick]",
  ].join(",");
  const seen = new Set<Element>();
  const out: Element[] = [];
  for (const element of Array.from(document.querySelectorAll(selector))) {
    if (out.length >= MAX_ELEMENTS) break;
    if (seen.has(element) || !isVisible(element)) continue;
    seen.add(element);
    out.push(element);
  }
  return out;
}

function allowElementFromRef(ref: string): Element | null {
  try {
    return document.querySelector(ref);
  } catch {
    throw new ContentToolError("bad_json", `invalid selector: ${JSON.stringify(ref)}`);
  }
}

function findMatches(args: JsonObject, signal: AbortSignal): JsonObject {
  assertNotAborted(signal);
  const query = argString(args, "query") ?? "";
  const explicitSelector = argString(args, "selector");
  const byCss = argString(args, "by") === "css" || argBoolean(args, "is_selector") === true;
  let cssSelector: string | undefined = explicitSelector;
  if (query.startsWith("css=")) cssSelector = query.slice(4);
  else if (!cssSelector && byCss) cssSelector = query;
  if (!cssSelector && query.length === 0) throw new ContentToolError("bad_json", '"query" must be a non-empty string');

  const matches: JsonObject[] = [];
  if (cssSelector !== undefined) {
    if (cssSelector.length === 0) throw new ContentToolError("bad_json", '"selector" must be a non-empty string');
    let nodes: Element[];
    try {
      nodes = Array.from(document.querySelectorAll(cssSelector));
    } catch {
      throw new ContentToolError("bad_json", `invalid selector: ${JSON.stringify(cssSelector)}`);
    }
    for (const element of nodes) {
      assertNotAborted(signal);
      if (matches.length >= MAX_FIND_MATCHES) break;
      if (!isVisible(element)) continue;
      matches.push({ ...describeElement(element), text: (element.textContent ?? "").replace(/\s+/g, " ").trim().slice(0, 200) });
    }
    return { matches };
  }

  const needle = query.toLowerCase();
  const body = document.body;
  if (!body) return { matches };
  const all = Array.from(body.querySelectorAll("*"));
  for (const element of all) {
    assertNotAborted(signal);
    if (matches.length >= MAX_FIND_MATCHES) break;
    if (!isVisible(element)) continue;
    const text = (element.textContent ?? "").toLowerCase();
    const aria = (element.getAttribute("aria-label") ?? "").toLowerCase();
    const placeholder = (element.getAttribute("placeholder") ?? "").toLowerCase();
    const nameAttr = (element.getAttribute("name") ?? "").toLowerCase();
    const alt = (element.getAttribute("alt") ?? "").toLowerCase();
    if (
      text.includes(needle) ||
      aria.includes(needle) ||
      placeholder.includes(needle) ||
      nameAttr.includes(needle) ||
      alt.includes(needle)
    ) {
      matches.push({
        ...describeElement(element),
        text: (element.textContent ?? "").replace(/\s+/g, " ").trim().slice(0, 200),
      });
    }
  }
  return { matches };
}

function readPage(signal: AbortSignal): JsonObject {
  assertNotAborted(signal);
  const elements = interactiveElements().map((element) => describeElement(element));
  return {
    title: document.title,
    url: window.location.href,
    origin: liveOrigin(),
    elements,
  };
}

function getPageText(signal: AbortSignal): JsonObject {
  assertNotAborted(signal);
  const raw = document.body?.innerText ?? "";
  return { text: raw.length > MAX_PAGE_TEXT_CHARS ? raw.slice(0, MAX_PAGE_TEXT_CHARS) : raw };
}

function formTarget(args: JsonObject): HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement {
  const selector = argString(args, "selector") ?? argString(args, "ref");
  if (!selector) throw new ContentToolError("bad_json", '"selector" or "ref" is required');
  const element = allowElementFromRef(selector);
  if (element === null) throw new ContentToolError("tool_unavailable", `element not found: ${selector}`);
  if (
    !(element instanceof HTMLInputElement) &&
    !(element instanceof HTMLTextAreaElement) &&
    !(element instanceof HTMLSelectElement)
  ) {
    throw new ContentToolError("tool_unavailable", "target is not an input, textarea or select");
  }
  return element;
}

function dispatchInputEvents(element: Element): void {
  element.dispatchEvent(new Event("input", { bubbles: true }));
  element.dispatchEvent(new Event("change", { bubbles: true }));
}

function formInput(args: JsonObject, signal: AbortSignal): JsonObject {
  assertNotAborted(signal);
  const element = formTarget(args);
  const rawValue = args.value;
  if (element instanceof HTMLInputElement && (element.type === "checkbox" || element.type === "radio")) {
    let checked: boolean;
    if (typeof rawValue === "boolean") {
      checked = rawValue;
    } else if (typeof rawValue === "string") {
      const lower = rawValue.toLowerCase();
      checked = lower === "true" || lower === "1" || lower === "on" || rawValue === element.value;
    } else if (typeof rawValue === "number") {
      checked = rawValue !== 0;
    } else {
      throw new ContentToolError("bad_json", '"value" must be a boolean or string');
    }
    if (element.type === "radio" && checked) {
      const name = element.name;
      if (name) {
        const scope = element.form ?? document;
        for (const peer of Array.from(scope.querySelectorAll(`input[type="radio"][name="${cssAttributeValue(name)}"]`))) {
          if (peer instanceof HTMLInputElement && peer !== element) peer.checked = false;
        }
      }
    }
    element.checked = checked;
    dispatchInputEvents(element);
    return {
      ok: true,
      selector: buildSelector(element),
      tag: "input",
      type: element.type,
      value: element.checked,
    };
  }

  if (element instanceof HTMLSelectElement) {
    const next = typeof rawValue === "string" ? rawValue : rawValue === null ? "" : String(rawValue ?? "");
    element.value = next;
    if (element.value !== next) {
      const option = Array.from(element.options).find((candidate) => candidate.text.trim() === next.trim());
      if (option) element.value = option.value;
    }
    dispatchInputEvents(element);
    return {
      ok: true,
      selector: buildSelector(element),
      tag: "select",
      type: "select-one",
      value: element.value,
    };
  }

  const next = typeof rawValue === "string" ? rawValue : rawValue === null ? "" : String(rawValue ?? "");
  // Check before events so a page input listener mutating el.type = "text" cannot leak the password.
  const isPassword = element instanceof HTMLInputElement && element.type.toLowerCase() === "password";
  element.value = next;
  dispatchInputEvents(element);
  const tag = element.tagName.toLowerCase();
  if (isPassword) {
    return {
      ok: true,
      selector: buildSelector(element),
      tag,
      type: "password",
      value: REDACTED_VALUE,
    };
  }
  return {
    ok: true,
    selector: buildSelector(element),
    tag,
    type: element instanceof HTMLInputElement ? element.type : tag === "textarea" ? "textarea" : "text",
    value: element.value,
  };
}

function pointTarget(args: JsonObject): { element: Element | null; x: number; y: number } {
  const selector = argString(args, "selector") ?? argString(args, "ref");
  const x = argNumber(args, "x") ?? 0;
  const y = argNumber(args, "y") ?? 0;
  if (selector) {
    const element = allowElementFromRef(selector);
    if (element === null) throw new ContentToolError("tool_unavailable", `element not found: ${selector}`);
    return { element, x, y };
  }
  if (typeof document.elementFromPoint === "function" && (argNumber(args, "x") !== undefined || argNumber(args, "y") !== undefined)) {
    return { element: document.elementFromPoint(x, y), x, y };
  }
  return { element: null, x, y };
}

function dispatchMouse(element: Element, type: string, x: number, y: number): void {
  const init: MouseEventInit = {
    bubbles: true,
    cancelable: true,
    view: window,
    clientX: x,
    clientY: y,
    button: 0,
  };
  element.dispatchEvent(new MouseEvent(type, init));
}

function clickTarget(element: Element, x: number, y: number, double: boolean): void {
  dispatchMouse(element, "pointerdown", x, y);
  dispatchMouse(element, "mousedown", x, y);
  if (element instanceof HTMLElement && typeof element.focus === "function") element.focus();
  dispatchMouse(element, "pointerup", x, y);
  dispatchMouse(element, "mouseup", x, y);
  if (element instanceof HTMLElement) element.click();
  else dispatchMouse(element, "click", x, y);
  if (double) {
    dispatchMouse(element, "click", x, y);
    dispatchMouse(element, "dblclick", x, y);
  }
}

function dispatchKey(element: Element, type: string, key: string, args: JsonObject): void {
  element.dispatchEvent(
    new KeyboardEvent(type, {
      key,
      code: argString(args, "code") ?? key,
      bubbles: true,
      cancelable: true,
      ctrlKey: argBoolean(args, "ctrl") === true || argBoolean(args, "ctrl_key") === true,
      metaKey: argBoolean(args, "meta") === true || argBoolean(args, "meta_key") === true,
      altKey: argBoolean(args, "alt") === true || argBoolean(args, "alt_key") === true,
      shiftKey: argBoolean(args, "shift") === true || argBoolean(args, "shift_key") === true,
    }),
  );
}

function abortableDelay(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    if (signal.aborted) {
      reject(new ContentToolError("stopped", "Call aborted"));
      return;
    }
    let timer: ReturnType<typeof setTimeout> | undefined;
    const onAbort = () => {
      if (timer !== undefined) clearTimeout(timer);
      reject(new ContentToolError("stopped", "Call aborted"));
    };
    signal.addEventListener("abort", onAbort, { once: true });
    timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
  });
}

async function computerAction(args: JsonObject, signal: AbortSignal): Promise<JsonObject> {
  assertNotAborted(signal);
  const action = (argString(args, "action") ?? "").toLowerCase();
  if (action.length === 0) throw new ContentToolError("bad_json", '"action" must be a non-empty string');

  if (action === "wait") {
    const rawMs = argNumber(args, "ms") ?? argNumber(args, "duration_ms") ?? argNumber(args, "timeout_ms") ?? 100;
    const ms = Math.max(0, Math.min(MAX_WAIT_MS, Math.round(rawMs)));
    await abortableDelay(ms, signal);
    assertNotAborted(signal);
    return { ok: true, action: "wait", waited_ms: ms };
  }

  if (action === "scroll") {
    assertNotAborted(signal);
    const dx = argNumber(args, "delta_x") ?? argNumber(args, "scroll_x") ?? 0;
    const dy = argNumber(args, "delta_y") ?? argNumber(args, "scroll_y") ?? argNumber(args, "y") ?? 0;
    const selector = argString(args, "selector") ?? argString(args, "ref");
    if (selector) {
      const element = allowElementFromRef(selector);
      if (element === null) throw new ContentToolError("tool_unavailable", `element not found: ${selector}`);
      if (typeof element.scrollBy === "function") element.scrollBy(dx, dy);
      else {
        element.scrollLeft += dx;
        element.scrollTop += dy;
      }
      assertNotAborted(signal);
      return { ok: true, action: "scroll", scroll_x: element.scrollLeft, scroll_y: element.scrollTop };
    }
    window.scrollBy(dx, dy);
    assertNotAborted(signal);
    return { ok: true, action: "scroll", scroll_x: window.scrollX, scroll_y: window.scrollY };
  }

  if (action === "key") {
    assertNotAborted(signal);
    const key = requireString(args, "key");
    const target = pointTarget(args).element ?? document.activeElement ?? document.body;
    if (target === null) throw new ContentToolError("tool_unavailable", "no target for key event");
    dispatchKey(target, "keydown", key, args);
    dispatchKey(target, "keyup", key, args);
    return { ok: true, action: "key", key };
  }

  const resolved = pointTarget(args);
  let target = resolved.element;
  if (action === "type") {
    target = target ?? document.activeElement ?? document.body;
    if (target === null) throw new ContentToolError("tool_unavailable", "no target for typing");
    assertNotAborted(signal);
    const text = argString(args, "text") ?? argString(args, "value") ?? "";
    const clear = argBoolean(args, "clear") === true || argBoolean(args, "replace") === true;
    const isPassword = target instanceof HTMLInputElement && target.type.toLowerCase() === "password";
    if (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement) {
      if (target instanceof HTMLElement) target.focus();
      target.value = clear ? text : `${target.value}${text}`;
      dispatchInputEvents(target);
    } else if (target instanceof HTMLElement && target.isContentEditable) {
      target.focus();
      target.textContent = clear ? text : `${target.textContent ?? ""}${text}`;
      dispatchInputEvents(target);
    } else {
      if (target instanceof HTMLElement) target.focus();
      for (const char of text) {
        assertNotAborted(signal);
        dispatchKey(target, "keydown", char, args);
        dispatchKey(target, "keyup", char, args);
      }
      dispatchInputEvents(target);
    }
    const out: JsonObject = {
      ok: true,
      action: "type",
      target: buildSelector(target),
      length: text.length,
    };
    if (!isPassword && (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement)) {
      out.value = target.value;
    }
    return out;
  }

  if (target === null && (action === "click" || action === "double_click" || action === "hover")) {
    if (resolved.x !== 0 || resolved.y !== 0) target = document.body;
  }
  if (target === null) throw new ContentToolError("tool_unavailable", "no target element found");
  assertNotAborted(signal);

  switch (action) {
    case "click":
      clickTarget(target, resolved.x, resolved.y, false);
      return { ok: true, action, target: buildSelector(target) };
    case "double_click":
      clickTarget(target, resolved.x, resolved.y, true);
      return { ok: true, action, target: buildSelector(target) };
    case "hover":
      dispatchMouse(target, "mouseover", resolved.x, resolved.y);
      dispatchMouse(target, "mouseenter", resolved.x, resolved.y);
      dispatchMouse(target, "mousemove", resolved.x, resolved.y);
      return { ok: true, action, target: buildSelector(target) };
    default:
      throw new ContentToolError("tool_unavailable", `unsupported computer action: ${action}`);
  }
}

function decodeBase64(base64: string): Uint8Array {
  let binary: string;
  try {
    binary = atob(base64);
  } catch {
    throw new ContentToolError("bad_json", "invalid base64 image payload");
  }
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index += 1) bytes[index] = binary.charCodeAt(index);
  return bytes;
}

function uploadImage(args: JsonObject, signal: AbortSignal): JsonObject {
  assertNotAborted(signal);
  const selector = argString(args, "selector") ?? argString(args, "ref");
  if (!selector) throw new ContentToolError("bad_json", '"selector" or "ref" is required');
  const element = allowElementFromRef(selector);
  if (element === null) throw new ContentToolError("tool_unavailable", `element not found: ${selector}`);
  if (!(element instanceof HTMLInputElement) || element.type !== "file") {
    throw new ContentToolError("tool_unavailable", "target is not an <input type=file>");
  }

  let payload = argString(args, "data_base64") ?? argString(args, "base64") ?? argString(args, "image_base64") ?? argString(args, "data");
  if (payload === undefined) throw new ContentToolError("bad_json", '"data_base64" is required');
  let mimeType = argString(args, "mime_type") ?? argString(args, "content_type") ?? "image/png";
  if (payload.startsWith("data:")) {
    const comma = payload.indexOf(",");
    if (comma < 0) throw new ContentToolError("bad_json", "invalid data URL payload");
    const header = payload.slice(5, comma);
    const parsedMime = header.split(";")[0];
    if (parsedMime) mimeType = parsedMime;
    payload = payload.slice(comma + 1);
  }
  if (payload.length === 0) throw new ContentToolError("bad_json", "image payload is empty");
  if (payload.length > MAX_UPLOAD_BASE64_CHARS) {
    throw new ContentToolError("frame_too_large", `image payload exceeds ${MAX_UPLOAD_BASE64_CHARS} characters`);
  }

  const bytes = decodeBase64(payload);
  const buffer = new ArrayBuffer(bytes.byteLength);
  new Uint8Array(buffer).set(bytes);
  const filename = argString(args, "filename") ?? "upload.png";
  const file = new File([buffer], filename, { type: mimeType });

  let assigned = false;
  if (typeof DataTransfer !== "undefined") {
    try {
      const transfer = new DataTransfer();
      transfer.items.add(file);
      element.files = transfer.files;
      assigned = true;
    } catch {
      assigned = false;
    }
  }
  if (!assigned) {
    const fallbackFiles = Object.assign([file], {
      item: (index: number) => (index === 0 ? file : null),
    });
    Object.defineProperty(element, "files", { value: fallbackFiles, configurable: true });
  }
  element.dispatchEvent(new Event("change", { bubbles: true }));
  return {
    ok: true,
    filename,
    mime_type: mimeType,
    size: bytes.byteLength,
  };
}

export async function executeContentTool(
  tool: BrowserTool,
  args: JsonObject,
  signal: AbortSignal,
): Promise<JsonValue> {
  assertNotAborted(signal);
  switch (tool) {
    case "read_page":
      return readPage(signal);
    case "find":
      return findMatches(args, signal);
    case "get_page_text":
      return getPageText(signal);
    case "form_input":
      return formInput(args, signal);
    case "computer":
      return computerAction(args, signal);
    case "upload_image":
      return uploadImage(args, signal);
    default:
      throw new ContentToolError("tool_unavailable", `content tool ${tool} is not handled in the page`);
  }
}

function abortAllInFlight(bindingId?: string): void {
  const aborted: InFlightCall[] = [];
  for (const [callId, call] of inFlightCalls) {
    if (bindingId !== undefined && call.bindingId !== bindingId) continue;
    inFlightCalls.delete(callId);
    aborted.push(call);
  }
  for (const call of aborted) call.controller.abort();
}

function errorResponse(
  callId: string,
  documentId: string,
  code: ErrorCode,
  message: string,
): ContentToolResponse {
  return {
    type: "TOOL_ERROR",
    call_id: callId,
    code,
    message,
    document_id: documentId,
    document_token: documentToken,
    origin: liveOrigin(),
  };
}

function showBanner(binding: BindingIdentity): void {
  activeBindings.set(binding.binding_id, binding);
  if (typeof document === "undefined") return;
  if (stopBanner === null) stopBanner = new StopBannerController();
  const banner = stopBanner;
  const onStop = (): void => {
    abortAllInFlight();
    const stoppedIds = [...activeBindings.keys()];
    activeBindings.clear();
    for (const bindingId of stoppedIds) removeConsoleChannel(bindingId);
    banner.markStopped();
    for (const bindingId of stoppedIds) sendToBackground({ type: "STOP_CLICKED", binding_id: bindingId });
  };
  if (banner.isMounted() && banner.getState() === "active") banner.update(binding);
  else banner.mount(binding, onStop);
}

function hideBanner(bindingId: string): void {
  if (!activeBindings.has(bindingId)) return;
  activeBindings.delete(bindingId);
  removeConsoleChannel(bindingId);
  abortAllInFlight(bindingId);
  if (activeBindings.size === 0 && stopBanner !== null) stopBanner.unmount();
}

function isContentRequest(raw: unknown): raw is ContentToolRequest {
  if (!isRecord(raw)) return false;
  return (
    raw.type === "TOOL_EXEC" ||
    raw.type === "TOOL_ABORT" ||
    raw.type === "STOP_BANNER_SHOW" ||
    raw.type === "STOP_BANNER_HIDE"
  );
}

export async function handleContentRequest(raw: ContentToolRequest): Promise<ContentToolResponse | null> {
  switch (raw.type) {
    case "STOP_BANNER_SHOW": {
      if (raw.expected_document_token !== undefined && raw.expected_document_token !== documentToken) return null;
      showBanner(raw.binding);
      if (typeof raw.console_channel_token === "string" && raw.console_channel_token.length > 0) {
        registerConsoleChannel(raw.binding, raw.console_channel_token);
      }
      return {
        type: "STOP_BANNER_ACK",
        binding_id: raw.binding.binding_id,
        document_token: documentToken,
        origin: liveOrigin(),
      };
    }
    case "STOP_BANNER_HIDE":
      hideBanner(raw.binding_id);
      return null;
    case "TOOL_ABORT": {
      const call = inFlightCalls.get(raw.call_id);
      if (call) {
        inFlightCalls.delete(raw.call_id);
        call.controller.abort();
      }
      return null;
    }
    case "TOOL_EXEC": {
      const { binding, call_id: callId } = raw;
      const bound = activeBindings.get(binding.binding_id);
      if (bound === undefined) {
        return errorResponse(callId, binding.document_id, "not_bound", "no active binding is shown on this document");
      }
      if (bound.document_id !== binding.document_id) {
        return errorResponse(callId, bound.document_id, "identity_mismatch", "binding document does not match registered grant");
      }
      if (raw.expected_document_token !== undefined && raw.expected_document_token !== documentToken) {
        return errorResponse(callId, bound.document_id, "identity_mismatch", "document token does not match this document");
      }
      let expectedOrigin: string;
      try {
        expectedOrigin = validateOrigin(bound.origin);
      } catch {
        return errorResponse(callId, bound.document_id, "identity_mismatch", "binding origin is invalid");
      }
      if (liveOrigin() !== expectedOrigin) {
        return errorResponse(callId, bound.document_id, "identity_mismatch", "live document origin does not match binding");
      }
      if ((bound.frame_id === "0") !== isTopFrame()) {
        return errorResponse(callId, bound.document_id, "identity_mismatch", "binding frame does not match this frame");
      }
      if (stopBanner === null || !stopBanner.isMounted() || stopBanner.getState() !== "active") {
        return errorResponse(callId, bound.document_id, "tool_unavailable", "In-tab Stop banner is not mounted");
      }
      if (inFlightCalls.has(callId)) {
        return errorResponse(callId, bound.document_id, "internal", `call ${callId} is already in flight`);
      }
      const controller = new AbortController();
      inFlightCalls.set(callId, { bindingId: bound.binding_id, controller });
      try {
        const result = await executeContentTool(raw.tool, raw.arguments, controller.signal);
        if (controller.signal.aborted) {
          return errorResponse(callId, bound.document_id, "stopped", "Call aborted");
        }
        return {
          type: "TOOL_RESULT",
          call_id: callId,
          result,
          document_id: bound.document_id,
          document_token: documentToken,
          origin: liveOrigin(),
        };
      } catch (error) {
        if (controller.signal.aborted) {
          return errorResponse(callId, bound.document_id, "stopped", "Call aborted");
        }
        if (error instanceof ContentToolError) {
          return errorResponse(callId, bound.document_id, error.code, error.message);
        }
        const message = error instanceof Error ? error.message : String(error);
        return errorResponse(callId, bound.document_id, "internal", message);
      } finally {
        if (inFlightCalls.get(callId)?.controller === controller) inFlightCalls.delete(callId);
      }
    }
  }
}

function formatConsoleArgs(args: unknown[]): string {
  const text = args
    .map((arg) => {
      if (typeof arg === "string") return arg;
      if (arg instanceof Error) return `${arg.name}: ${arg.message}`;
      try {
        const serialized = JSON.stringify(arg);
        return serialized === undefined ? String(arg) : serialized;
      } catch {
        return String(arg);
      }
    })
    .join(" ");
  return text.length > MAX_CONSOLE_TEXT_CHARS ? text.slice(0, MAX_CONSOLE_TEXT_CHARS) : text;
}

function emitConsoleEntry(
  bindingId: string,
  level: ConsoleLevel,
  text: string,
  timestampMs: number,
  source: "isolated" | "bridge",
): void {
  const bound = activeBindings.get(bindingId);
  if (bound === undefined) return;
  const now = Date.now();
  const boundedText = text.length > MAX_CONSOLE_TEXT_CHARS ? text.slice(0, MAX_CONSOLE_TEXT_CHARS) : text;
  // The isolated console wrapper and the MAIN-world bridge can both see the same page log.
  const duplicate = recentConsoleEntries.some(
    (entry) =>
      entry.source !== source &&
      entry.level === level &&
      entry.text === boundedText &&
      Math.abs(entry.timestamp_ms - timestampMs) <= CONSOLE_DEDUP_WINDOW_MS &&
      now - entry.forwarded_at <= CONSOLE_DEDUP_WINDOW_MS,
  );
  recentConsoleEntries.push({ level, text: boundedText, timestamp_ms: timestampMs, source, forwarded_at: now });
  if (recentConsoleEntries.length > 32) recentConsoleEntries.shift();
  if (duplicate) return;
  sendToBackground({
    type: "CONSOLE_ENTRY",
    entry: {
      level,
      text: boundedText,
      timestamp_ms: timestampMs,
      document_id: bound.document_id,
      origin: liveOrigin(),
    },
  });
}

function removeConsoleChannel(bindingId: string): void {
  const channel = consoleChannels.get(bindingId);
  if (channel === undefined) return;
  consoleChannels.delete(bindingId);
  if (typeof window !== "undefined") window.removeEventListener(channel.eventName, channel.listener);
}

function registerConsoleChannel(binding: BindingIdentity, channelToken: string): void {
  removeConsoleChannel(binding.binding_id);
  if (typeof window === "undefined") return;
  const eventName = `__akort_console_${channelToken}`;
  const listener = (event: Event): void => {
    if (!activeBindings.has(binding.binding_id)) return;
    const rawDetail = (event as CustomEvent<unknown>).detail;
    let detail: unknown = rawDetail;
    if (typeof rawDetail === "string") {
      try {
        detail = JSON.parse(rawDetail);
      } catch {
        return;
      }
    }
    if (!isRecord(detail)) return;
    const level = detail.level;
    if (typeof level !== "string" || !(CONSOLE_LEVELS as readonly string[]).includes(level)) return;
    const text = detail.text;
    if (typeof text !== "string") return;
    const timestampMs = typeof detail.timestamp_ms === "number" && Number.isFinite(detail.timestamp_ms) ? detail.timestamp_ms : Date.now();
    emitConsoleEntry(binding.binding_id, level as ConsoleLevel, text, timestampMs, "bridge");
  };
  window.addEventListener(eventName, listener);
  consoleChannels.set(binding.binding_id, { eventName, listener });
}

function installConsoleCapture(): void {
  if (consoleCaptureInstalled) return;
  consoleCaptureInstalled = true;
  const pageConsole = console as unknown as Record<string, ((...args: unknown[]) => void) | undefined>;
  for (const level of CONSOLE_LEVELS) {
    const original = pageConsole[level];
    if (typeof original !== "function") continue;
    pageConsole[level] = (...args: unknown[]) => {
      original.apply(console, args);
      const first = activeBindings.keys().next().value as string | undefined;
      if (first === undefined) return;
      emitConsoleEntry(first, level satisfies ConsoleLevel, formatConsoleArgs(args), Date.now(), "isolated");
    };
  }
}

function registerRuntimeListener(): void {
  const globals = runtimeGlobals();
  const runtime = runtimeApi();
  const onMessage = runtime?.onMessage;
  if (!onMessage) return;
  if (globals.browser?.runtime) {
    onMessage.addListener((raw: unknown) => {
      if (!isContentRequest(raw)) return undefined;
      if (raw.type === "TOOL_EXEC" || raw.type === "STOP_BANNER_SHOW") return handleContentRequest(raw);
      void handleContentRequest(raw);
      return undefined;
    });
    return;
  }
  onMessage.addListener((raw: unknown, _sender?: unknown, sendResponse?: unknown) => {
    if (!isContentRequest(raw)) return undefined;
    if (raw.type !== "TOOL_EXEC" && raw.type !== "STOP_BANNER_SHOW") {
      void handleContentRequest(raw);
      return undefined;
    }
    const respond = typeof sendResponse === "function" ? (sendResponse as (response: unknown) => void) : undefined;
    void handleContentRequest(raw).then((response) => {
      if (respond && response !== null) respond(response);
    });
    return true;
  });
}

export function initContentScript(): void {
  if (initialized) return;
  if (runtimeApi() === undefined) return;
  initialized = true;
  registerRuntimeListener();
  installConsoleCapture();
  sendToBackground({
    type: "CONTENT_READY",
    instance_token: documentToken,
    origin: liveOrigin(),
    is_top_frame: isTopFrame(),
  });
}

if (runtimeApi() !== undefined && typeof window !== "undefined" && typeof document !== "undefined") {
  initContentScript();
}

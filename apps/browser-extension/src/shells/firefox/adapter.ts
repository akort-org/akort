// SPDX-License-Identifier: AGPL-3.0-only
import { AKORT_TAB_GROUP_TITLE, ProtocolError } from "../../core/protocol";
import {
  type BrowserPlatform,
  type ConsoleEntry,
  type LiveTabIdentity,
  type NativePort,
  type NetworkRequestEntry,
  type Screenshot,
  type ScreenshotOptions,
} from "../../core/platform";

type BrowserEvent<Args extends unknown[]> = {
  addListener(listener: (...args: Args) => void, ...extra: unknown[]): void;
  removeListener(listener: (...args: Args) => void): void;
};

export interface FirefoxRuntimePort {
  postMessage(message: unknown): void;
  disconnect(): void;
  onMessage: BrowserEvent<[message: unknown]>;
  onDisconnect: BrowserEvent<[port: FirefoxRuntimePort]>;
  error?: { message?: string };
}

export interface FirefoxManifest {
  version: string;
  id?: string;
}

export interface FirefoxRuntime {
  getManifest(): FirefoxManifest;
  getURL(path: string): string;
  connectNative(application: string): FirefoxRuntimePort;
  lastError?: { message?: string };
  id?: string;
}

export interface FirefoxTab {
  id?: number;
  windowId?: number;
  url?: string;
  pendingUrl?: string;
  title?: string;
  active?: boolean;
  groupId?: number;
}

export interface FirefoxTabGroup {
  id: number;
  windowId?: number;
  title?: string;
  color?: string;
  collapsed?: boolean;
}

export interface FirefoxTabs {
  get(tabId: number): Promise<FirefoxTab | undefined>;
  query(queryInfo: {
    active?: boolean;
    currentWindow?: boolean;
    lastFocusedWindow?: boolean;
    windowId?: number;
    groupId?: number;
  }): Promise<FirefoxTab[]>;
  create(createProperties: { url?: string; active?: boolean }): Promise<FirefoxTab>;
  update(tabId: number, updateProperties: { url?: string; active?: boolean }): Promise<FirefoxTab>;
  remove(tabId: number): Promise<void>;
  group?(options: { tabIds: number | number[]; groupId?: number }): Promise<number>;
  sendMessage(tabId: number, message: unknown, options?: { frameId?: number; documentId?: string }): Promise<unknown>;
  captureVisibleTab?(windowId?: number | null, options?: { format?: "png" | "jpeg"; quality?: number }): Promise<string>;
  captureTab?(tabId: number, options?: { format?: "png" | "jpeg"; quality?: number }): Promise<string>;
  onRemoved?: BrowserEvent<[tabId: number, removeInfo: { windowId: number; isWindowClosing: boolean }]>;
  onUpdated?: BrowserEvent<[tabId: number, changeInfo: { url?: string; groupId?: number; title?: string; status?: string }, tab: FirefoxTab]>;
  onActivated?: BrowserEvent<[activeInfo: { tabId: number; windowId: number }]>;
}

export interface FirefoxTabGroups {
  get(groupId: number): Promise<FirefoxTabGroup | undefined>;
  query(queryInfo: { title?: string; windowId?: number }): Promise<FirefoxTabGroup[]>;
  update(groupId: number, properties: { title?: string; color?: string; collapsed?: boolean }): Promise<FirefoxTabGroup>;
  onUpdated?: BrowserEvent<[group: FirefoxTabGroup]>;
  onRemoved?: BrowserEvent<[group: FirefoxTabGroup]>;
}

export interface FirefoxWindow {
  id?: number;
  width?: number;
  height?: number;
}

export interface FirefoxWindows {
  update(windowId: number, updateInfo: { width?: number; height?: number; state?: string; focused?: boolean }): Promise<FirefoxWindow | undefined>;
}

export interface FirefoxInjectionTarget {
  tabId: number;
  frameIds?: number[];
  documentIds?: string[];
}

export interface FirefoxScriptInjection {
  target: FirefoxInjectionTarget;
  func?: (...args: never[]) => unknown;
  args?: unknown[];
  world?: "ISOLATED" | "MAIN";
}

export interface FirefoxInjectionResult {
  result?: unknown;
  frameId?: number;
  documentId?: string;
  error?: unknown;
}

export interface FirefoxScripting {
  executeScript(injection: FirefoxScriptInjection | FirefoxScriptInjection[]): Promise<FirefoxInjectionResult[]>;
}

export interface FirefoxWebNavigationDetails {
  tabId: number;
  frameId: number;
  url: string;
  documentId?: string;
  error?: string;
  timeStamp?: number;
}

export interface FirefoxWebNavigation {
  onBeforeNavigate?: BrowserEvent<[details: FirefoxWebNavigationDetails]>;
  onCommitted?: BrowserEvent<[details: FirefoxWebNavigationDetails]>;
  onCompleted?: BrowserEvent<[details: FirefoxWebNavigationDetails]>;
  onHistoryStateUpdated?: BrowserEvent<[details: FirefoxWebNavigationDetails]>;
  onReferenceFragmentUpdated?: BrowserEvent<[details: FirefoxWebNavigationDetails]>;
  onErrorOccurred?: BrowserEvent<[details: FirefoxWebNavigationDetails]>;
}

export interface FirefoxHttpHeader {
  name: string;
  value?: string;
}

export interface FirefoxWebRequestDetails {
  requestId: string;
  tabId?: number;
  frameId?: number;
  url: string;
  method: string;
  originUrl?: string;
  documentUrl?: string;
  requestHeaders?: FirefoxHttpHeader[];
  responseHeaders?: FirefoxHttpHeader[];
  statusCode?: number;
  timeStamp?: number;
  documentId?: string;
  redirectUrl?: string;
}

export interface FirefoxWebRequest {
  onSendHeaders?: BrowserEvent<[details: FirefoxWebRequestDetails]>;
  onHeadersReceived?: BrowserEvent<[details: FirefoxWebRequestDetails]>;
  onCompleted?: BrowserEvent<[details: FirefoxWebRequestDetails]>;
  onErrorOccurred?: BrowserEvent<[details: FirefoxWebRequestDetails]>;
  onBeforeRedirect?: BrowserEvent<[details: FirefoxWebRequestDetails]>;
}

export interface FirefoxStorageArea {
  get(keys: string | string[] | Record<string, unknown> | null): Promise<Record<string, unknown>>;
  set(items: Record<string, unknown>): Promise<void>;
}

export interface FirefoxStorage {
  local: FirefoxStorageArea;
}

export interface FirefoxApi {
  runtime: FirefoxRuntime;
  tabs?: FirefoxTabs;
  tabGroups?: FirefoxTabGroups;
  windows?: FirefoxWindows;
  scripting?: FirefoxScripting;
  webNavigation?: FirefoxWebNavigation;
  webRequest?: FirefoxWebRequest;
  storage?: FirefoxStorage;
}

interface FrameDocument {
  documentId: string;
  url: string;
  origin: string;
  nativeDocumentId: boolean;
  contentReadyToken: string | null;
}

const MAX_BUFFER_ENTRIES = 200;
const MAX_PENDING_REQUESTS = 500;
const PROFILE_ID_STORAGE_KEY = "akort_browser_profile_id";
const NAVIGATION_COMMIT_TIMEOUT_MS = 15_000;
const MAX_PENDING_NAVIGATIONS_PER_TAB = 16;

interface PendingNavigationChain {
  urls: Set<string>;
  timeStamp: number;
}

function subscribeEvent<Args extends unknown[]>(
  event: BrowserEvent<Args> | undefined,
  listener: (...args: Args) => void,
): () => void {
  if (!event) return () => undefined;
  event.addListener(listener);
  return () => event.removeListener(listener);
}

function isNativeDocumentId(documentId: string | undefined): documentId is string {
  return typeof documentId === "string" && documentId.length > 0;
}

function requestOriginToken(url: string | undefined): string {
  return originOf(url);
}

class RingBuffer<T> {
  #items: T[] = [];

  push(item: T): void {
    if (this.#items.length >= MAX_BUFFER_ENTRIES) this.#items.shift();
    this.#items.push(item);
  }

  snapshot(limit?: number): T[] {
    if (limit === undefined) return this.#items.slice();
    const count = Math.max(0, Math.min(Math.floor(limit), this.#items.length));
    return this.#items.slice(this.#items.length - count);
  }

  clear(): void {
    this.#items = [];
  }
}

function parseTabId(tabId: string): number | null {
  if (!/^\d+$/.test(tabId)) return null;
  const value = Number(tabId);
  return Number.isSafeInteger(value) ? value : null;
}

function parseFrameId(frameId: string): number | null {
  if (!/^\d+$/.test(frameId)) return null;
  const value = Number(frameId);
  return Number.isSafeInteger(value) ? value : null;
}

function originOf(url: string | undefined): string {
  if (!url) return "";
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return "";
    return parsed.origin;
  } catch {
    return "";
  }
}

function normalizeComparableUrl(raw: string): string {
  try {
    return new URL(raw).href;
  } catch {
    return raw;
  }
}

function abortReason(signal: AbortSignal): unknown {
  return signal.reason !== undefined ? signal.reason : new Error("Aborted");
}

function raceAbort<T>(promise: Promise<T>, signal: AbortSignal): Promise<T> {
  if (signal.aborted) {
    promise.catch(() => undefined);
    return Promise.reject(abortReason(signal));
  }
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => reject(abortReason(signal));
    signal.addEventListener("abort", onAbort, { once: true });
    promise.then(
      (value) => {
        signal.removeEventListener("abort", onAbort);
        resolve(value);
      },
      (error: unknown) => {
        signal.removeEventListener("abort", onAbort);
        reject(error);
      },
    );
  });
}

function normalizeHeaders(headers: FirefoxHttpHeader[] | undefined): Record<string, string> {
  const values = new Map<string, string>();
  for (const header of headers ?? []) {
    if (!header || typeof header.name !== "string") continue;
    const key = header.name.toLowerCase();
    const value = typeof header.value === "string" ? header.value : "";
    const existing = values.get(key);
    values.set(key, existing === undefined ? value : `${existing}, ${value}`);
  }
  return Object.fromEntries(values);
}

function cloneNetworkEntry(entry: NetworkRequestEntry): NetworkRequestEntry {
  return {
    ...entry,
    request_headers: { ...entry.request_headers },
    ...(entry.response_headers ? { response_headers: { ...entry.response_headers } } : {}),
  };
}

function generateId(prefix: string): string {
  const cryptoApi = (globalThis as unknown as { crypto?: { randomUUID?: () => string } }).crypto;
  if (cryptoApi?.randomUUID) return `${prefix}-${cryptoApi.randomUUID()}`;
  return `${prefix}-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
}

function fallbackProfileId(version: string, runtimeId: string | undefined): string {
  const source = `${version}:${runtimeId ?? "akort"}`;
  let hash = 2166136261;
  for (let index = 0; index < source.length; index += 1) {
    hash ^= source.charCodeAt(index);
    hash = Math.imul(hash, 16777619);
  }
  return `akort-profile-${(hash >>> 0).toString(16)}`;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

export async function runPageSource(source: string, abortEventName: string, bindingStopEventName?: string): Promise<unknown> {
  // Serialized into the page MAIN world by scripting.executeScript, so it must not reference module scope.
  type TimerHandler = string | ((...args: unknown[]) => void);
  const page = globalThis as unknown as {
    addEventListener(type: string, listener: () => void, options?: { once: boolean }): void;
    removeEventListener(type: string, listener: () => void): void;
    setTimeout(handler: TimerHandler, ms?: number, ...args: unknown[]): number;
    clearTimeout(id?: number): void;
    setInterval(handler: TimerHandler, ms?: number, ...args: unknown[]): number;
    clearInterval(id?: number): void;
    requestAnimationFrame?(callback: (time: number) => void): number;
    cancelAnimationFrame?(id: number): void;
    fetch(input: unknown, init?: RequestInit): Promise<unknown>;
  };
  const ctrl = new AbortController();
  const timeouts = new Set<number>();
  const intervals = new Set<number>();
  const rafs = new Set<number>();
  const stringTimeoutCompanions = new Map<number, number>();
  let hasFetch = false;
  let settled = false;
  let detached = false;
  const stopped = (): Error => new DOMException("Akort stopped", "AbortError");
  const cancelAll = (): void => {
    for (const id of timeouts) page.clearTimeout(id);
    for (const id of stringTimeoutCompanions.values()) page.clearTimeout(id);
    stringTimeoutCompanions.clear();
    for (const id of intervals) page.clearInterval(id);
    for (const id of rafs) page.cancelAnimationFrame?.(id);
    timeouts.clear();
    intervals.clear();
    rafs.clear();
  };
  const detachAll = (): void => {
    if (detached) return;
    detached = true;
    page.removeEventListener(abortEventName, onAbort);
    if (bindingStopEventName !== undefined) page.removeEventListener(bindingStopEventName, onAbort);
    page.removeEventListener("pagehide", onAbort);
  };
  const maybeDetach = (): void => {
    if (detached) return;
    if (ctrl.signal.aborted) {
      detachAll();
      return;
    }
    // A fetched Response body can stream long after headers, so fetch users stay stoppable until Stop or pagehide.
    if (settled && !hasFetch && timeouts.size === 0 && intervals.size === 0 && rafs.size === 0) detachAll();
  };
  const onAbort = (): void => {
    ctrl.abort(stopped());
    cancelAll();
    maybeDetach();
  };
  // Listeners outlive the script's own promise so Stop still cancels timers and fetches it left running.
  page.addEventListener(abortEventName, onAbort, { once: true });
  if (bindingStopEventName !== undefined) page.addEventListener(bindingStopEventName, onAbort, { once: true });
  page.addEventListener("pagehide", onAbort, { once: true });

  const scopedSetTimeout = (handler: TimerHandler, ms?: number, ...args: unknown[]): number => {
    if (ctrl.signal.aborted) return 0;
    let id = 0;
    const untrack = (): void => {
      timeouts.delete(id);
      stringTimeoutCompanions.delete(id);
      maybeDetach();
    };
    if (typeof handler !== "function") {
      id = page.setTimeout(handler, ms, ...args);
      timeouts.add(id);
      // A same-delay timer queued right after the string timer fires after it, marking it done without eval.
      stringTimeoutCompanions.set(id, page.setTimeout(untrack, ms));
      return id;
    }
    id = page.setTimeout((...callArgs: unknown[]): void => {
      try {
        handler(...callArgs);
      } finally {
        untrack();
      }
    }, ms, ...args);
    timeouts.add(id);
    return id;
  };
  const scopedClearTimeout = (id?: number): void => {
    if (id !== undefined) {
      timeouts.delete(id);
      page.clearTimeout(stringTimeoutCompanions.get(id));
      stringTimeoutCompanions.delete(id);
    }
    page.clearTimeout(id);
    maybeDetach();
  };
  const scopedSetInterval = (handler: TimerHandler, ms?: number, ...args: unknown[]): number => {
    if (ctrl.signal.aborted) return 0;
    const id = page.setInterval(handler, ms, ...args);
    intervals.add(id);
    return id;
  };
  const scopedClearInterval = (id?: number): void => {
    if (id !== undefined) intervals.delete(id);
    page.clearInterval(id);
    maybeDetach();
  };
  const scopedRaf = (callback: (time: number) => void): number => {
    if (ctrl.signal.aborted || typeof page.requestAnimationFrame !== "function") return 0;
    let id = 0;
    id = page.requestAnimationFrame((time) => {
      try {
        callback(time);
      } finally {
        rafs.delete(id);
        maybeDetach();
      }
    });
    rafs.add(id);
    return id;
  };
  const scopedCancelRaf = (id: number): void => {
    rafs.delete(id);
    page.cancelAnimationFrame?.(id);
    maybeDetach();
  };
  const scopedFetch = (input: unknown, init?: RequestInit): Promise<unknown> => {
    if (ctrl.signal.aborted) return Promise.reject(stopped());
    const userSignal = init?.signal ?? null;
    let signal: AbortSignal = ctrl.signal;
    if (userSignal) {
      const anyFn = (AbortSignal as unknown as { any?: (signals: AbortSignal[]) => AbortSignal }).any;
      if (typeof anyFn === "function") {
        signal = anyFn.call(AbortSignal, [ctrl.signal, userSignal]);
      } else {
        const linked = new AbortController();
        const forward = (from: AbortSignal) => (): void => linked.abort(from.reason);
        if (userSignal.aborted) linked.abort(userSignal.reason);
        else userSignal.addEventListener("abort", forward(userSignal), { once: true });
        ctrl.signal.addEventListener("abort", forward(ctrl.signal), { once: true });
        signal = linked.signal;
      }
    }
    const pageFetch = page.fetch.bind(page);
    hasFetch = true;
    try {
      return pageFetch(input, { ...init, signal });
    } catch (error) {
      return Promise.reject(error);
    }
  };

  const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor as new (
    ...args: string[]
  ) => (...args: unknown[]) => Promise<unknown>;
  const params = [
    "akortSignal",
    "signal",
    "setTimeout",
    "clearTimeout",
    "setInterval",
    "clearInterval",
    "requestAnimationFrame",
    "cancelAnimationFrame",
    "fetch",
  ];
  const aborted = new Promise<never>((_, reject) => {
    ctrl.signal.addEventListener("abort", () => reject(stopped()), { once: true });
  });
  aborted.catch(() => undefined);
  try {
    let fn: (...args: unknown[]) => Promise<unknown>;
    try {
      fn = new AsyncFunction(...params, `return (${source}\n);`);
    } catch (error) {
      if ((error as { name?: unknown } | null)?.name !== "SyntaxError") throw error;
      fn = new AsyncFunction(...params, source);
    }
    const value = await Promise.race([
      fn(
        ctrl.signal,
        ctrl.signal,
        scopedSetTimeout,
        scopedClearTimeout,
        scopedSetInterval,
        scopedClearInterval,
        scopedRaf,
        scopedCancelRaf,
        scopedFetch,
      ),
      aborted,
    ]);
    return value === undefined ? null : value;
  } finally {
    settled = true;
    if (ctrl.signal.aborted) cancelAll();
    maybeDetach();
  }
}

function bindingStopEventName(bindingId: string): string {
  return `__akort_stop_binding_${bindingId}`;
}

function dispatchAbort(eventName: string): void {
  // Dispatched in the target page's main world so a running script's AbortSignal can observe cancellation.
  const target = globalThis as unknown as { dispatchEvent?: (event: unknown) => boolean; CustomEvent?: new (type: string) => unknown };
  if (typeof target.dispatchEvent !== "function" || typeof target.CustomEvent !== "function") return;
  target.dispatchEvent(new target.CustomEvent(eventName));
}

function installMainConsoleBridge(channelToken: string): void {
  // Runs in the page MAIN world; details are JSON strings so they cross Firefox's Xray boundary intact.
  const hookKey = Symbol.for("akort.console.bridge");
  const maxChannels = 16;
  const scope = globalThis as unknown as {
    console?: Record<string, unknown>;
    dispatchEvent?: (event: unknown) => boolean;
    CustomEvent?: new (type: string, init?: { detail?: unknown }) => unknown;
    [hookKey]?: { channels: Set<string> };
  };
  const existing = scope[hookKey];
  if (existing !== undefined && existing !== null && existing.channels instanceof Set) {
    existing.channels.delete(channelToken);
    existing.channels.add(channelToken);
    while (existing.channels.size > maxChannels) {
      const oldest = existing.channels.values().next();
      if (oldest.done) break;
      existing.channels.delete(oldest.value);
    }
    return;
  }
  if (typeof scope.dispatchEvent !== "function" || typeof scope.CustomEvent !== "function") return;
  const pageConsole = scope.console;
  if (!pageConsole) return;
  const state = { channels: new Set<string>([channelToken]) };
  scope[hookKey] = state;
  const dispatch = scope.dispatchEvent.bind(scope);
  const CustomEventCtor = scope.CustomEvent;
  for (const level of ["log", "info", "warn", "error", "debug"] as const) {
    const original = pageConsole[level];
    if (typeof original !== "function") continue;
    const originalFn = original as (...args: unknown[]) => unknown;
    pageConsole[level] = (...args: unknown[]): unknown => {
      const result = originalFn.apply(pageConsole, args);
      try {
        const joined = args
          .map((arg) => {
            if (typeof arg === "string") return arg;
            if (arg instanceof Error) return `${arg.name}: ${arg.message}`;
            try {
              const encoded = JSON.stringify(arg);
              return encoded === undefined ? String(arg) : encoded;
            } catch {
              return String(arg);
            }
          })
          .join(" ");
        const text = joined.length > 2048 ? joined.slice(0, 2048) : joined;
        const payload = JSON.stringify({ level, text, timestamp_ms: Date.now() });
        for (const token of state.channels) {
          dispatch(new CustomEventCtor(`__akort_console_${token}`, { detail: payload }));
        }
      } catch {
        // A page can make CustomEvent or dispatchEvent throw; console capture stays best-effort.
      }
      return result;
    };
  }
}

function wrapNativePort(port: FirefoxRuntimePort, runtime: FirefoxRuntime): NativePort {
  return {
    postMessage(message: unknown): void {
      port.postMessage(message);
    },
    disconnect(): void {
      port.disconnect();
    },
    onMessage(cb: (msg: unknown) => void): () => void {
      const listener = (message: unknown) => cb(message);
      port.onMessage.addListener(listener);
      return () => port.onMessage.removeListener(listener);
    },
    onDisconnect(cb: (error?: string) => void): () => void {
      const listener = (disconnectedPort: FirefoxRuntimePort) => {
        const error = runtime.lastError?.message ?? disconnectedPort.error?.message;
        cb(error);
      };
      port.onDisconnect.addListener(listener);
      return () => port.onDisconnect.removeListener(listener);
    },
  };
}

export class FirefoxPlatformAdapter implements BrowserPlatform {
  readonly browser = "firefox" as const;
  readonly extensionVersion: string;
  readonly ready: Promise<void>;

  readonly #browser: FirefoxApi;
  #profileId: string;
  #managedTabs = new Set<string>();
  #ownedAkortGroupId: number | null = null;

  readonly #frameDocuments = new Map<number, Map<number, FrameDocument>>();
  readonly #consoleBuffers = new Map<number, RingBuffer<ConsoleEntry>>();
  readonly #networkBuffers = new Map<number, RingBuffer<NetworkRequestEntry>>();
  readonly #pendingRequests = new Map<string, NetworkRequestEntry>();
  readonly #lastIdentityKeys = new Map<string, string>();
  readonly #navigatingTabs = new Set<number>();
  readonly #pendingNavigations = new Map<number, PendingNavigationChain[]>();
  #lastCommittedChain: { details: FirefoxWebNavigationDetails; chain: PendingNavigationChain } | null = null;

  readonly #tabChangedListeners = new Set<(tab: LiveTabIdentity) => void>();
  readonly #tabClosedListeners = new Set<(tabId: string) => void>();
  readonly #stopRequestedListeners = new Set<(tabId: string) => void>();

  #documentCounter = 0;
  readonly #documentPrefix = generateId("doc");

  constructor(browserApi?: FirefoxApi) {
    const api = browserApi ?? (globalThis as unknown as { browser?: FirefoxApi }).browser;
    if (!api) throw new Error("browser API is unavailable");
    this.#browser = api;
    this.extensionVersion = api.runtime.getManifest().version;
    this.#profileId = fallbackProfileId(this.extensionVersion, api.runtime.id);
    this.ready = this.#initProfileId();
    this.#registerListeners();
  }

  get profileId(): string {
    return this.#profileId;
  }

  async #initProfileId(): Promise<void> {
    const storage = this.#browser.storage?.local;
    if (!storage) return;
    try {
      const stored = await storage.get(PROFILE_ID_STORAGE_KEY);
      const existing = isRecord(stored) ? stored[PROFILE_ID_STORAGE_KEY] : undefined;
      if (typeof existing === "string" && existing.length > 0) {
        this.#profileId = existing;
        return;
      }
      const generated = generateId("akort-profile");
      this.#profileId = generated;
      try {
        await storage.set({ [PROFILE_ID_STORAGE_KEY]: generated });
      } catch {
        this.#profileId = fallbackProfileId(this.extensionVersion, this.#browser.runtime.id);
      }
    } catch {
      this.#profileId = fallbackProfileId(this.extensionVersion, this.#browser.runtime.id);
    }
  }

  #requireTabs(): FirefoxTabs {
    const tabs = this.#browser.tabs;
    if (!tabs) throw new Error("browser.tabs is unavailable");
    return tabs;
  }

  #nativeTabGroupingSupported(): boolean {
    return typeof this.#browser.tabGroups === "object" && typeof this.#browser.tabs?.group === "function";
  }

  #requireTabGroups(): FirefoxTabGroups {
    const tabGroups = this.#browser.tabGroups;
    if (!tabGroups) throw new Error("browser.tabGroups is unavailable");
    return tabGroups;
  }

  #requireWindows(): FirefoxWindows {
    const windows = this.#browser.windows;
    if (!windows) throw new Error("browser.windows is unavailable");
    return windows;
  }

  #requireScripting(): FirefoxScripting {
    const scripting = this.#browser.scripting;
    if (!scripting) throw new Error("browser.scripting is unavailable");
    return scripting;
  }

  connectNative(hostName: string): NativePort {
    const port = this.#browser.runtime.connectNative(hostName);
    return wrapNativePort(port, this.#browser.runtime);
  }

  #consoleBuffer(tabId: number): RingBuffer<ConsoleEntry> {
    let buffer = this.#consoleBuffers.get(tabId);
    if (!buffer) {
      buffer = new RingBuffer<ConsoleEntry>();
      this.#consoleBuffers.set(tabId, buffer);
    }
    return buffer;
  }

  #networkBuffer(tabId: number): RingBuffer<NetworkRequestEntry> {
    let buffer = this.#networkBuffers.get(tabId);
    if (!buffer) {
      buffer = new RingBuffer<NetworkRequestEntry>();
      this.#networkBuffers.set(tabId, buffer);
    }
    return buffer;
  }

  #nextDocumentId(): string {
    this.#documentCounter += 1;
    return `${this.#documentPrefix}-${this.#documentCounter}`;
  }

  #frameMap(tabId: number): Map<number, FrameDocument> {
    let frames = this.#frameDocuments.get(tabId);
    if (!frames) {
      frames = new Map<number, FrameDocument>();
      this.#frameDocuments.set(tabId, frames);
    }
    return frames;
  }

  #getDocument(tabId: number, frameId: number): FrameDocument | undefined {
    return this.#frameDocuments.get(tabId)?.get(frameId);
  }

  #setDocument(tabId: number, frameId: number, document: FrameDocument, clearOtherFrames: boolean): FrameDocument {
    const frames = clearOtherFrames ? new Map<number, FrameDocument>() : this.#frameMap(tabId);
    frames.set(frameId, document);
    this.#frameDocuments.set(tabId, frames);
    return document;
  }

  #ensureDocument(tabId: number, frameId: number, url: string): FrameDocument {
    const existing = this.#getDocument(tabId, frameId);
    if (existing && existing.url === url) return existing;
    const document: FrameDocument = {
      documentId: this.#nextDocumentId(),
      url,
      origin: originOf(url),
      nativeDocumentId: false,
      contentReadyToken: null,
    };
    return this.#setDocument(tabId, frameId, document, frameId === 0);
  }

  #identityKey(tab: LiveTabIdentity): string {
    return JSON.stringify([
      tab.tab_id,
      tab.frame_id,
      tab.document_id,
      tab.origin,
      tab.url,
      tab.group_id ?? null,
      tab.window_id ?? null,
      tab.active ?? false,
      tab.title ?? "",
      tab.document_token ?? null,
      tab.native_document_id ?? false,
    ]);
  }

  #emitTabChanged(tab: LiveTabIdentity): void {
    const keyTab = `${tab.tab_id}:${tab.frame_id}`;
    const key = this.#identityKey(tab);
    if (this.#lastIdentityKeys.get(keyTab) === key) return;
    this.#lastIdentityKeys.set(keyTab, key);
    for (const listener of [...this.#tabChangedListeners]) {
      try {
        listener(tab);
      } catch {
        // A listener failure must not break browser event handling.
      }
    }
  }

  async #emitIdentityForTab(tabId: number, frameId: number): Promise<void> {
    const identity = await this.getTabIdentity(String(tabId), String(frameId));
    if (!identity) return;
    this.#emitTabChanged(identity);
  }

  #recordNavigation(details: FirefoxWebNavigationDetails, mode: "committed" | "completed" | "history"): void {
    if (!Number.isInteger(details.tabId) || details.tabId < 0) return;
    if (!Number.isInteger(details.frameId) || details.frameId < 0) return;
    const tabId = details.tabId;
    const frameId = details.frameId;
    const existing = this.#getDocument(tabId, frameId);
    const nativeId = isNativeDocumentId(details.documentId) ? details.documentId : null;
    let document: FrameDocument;
    if (mode === "committed") {
      // Every committed document is a new document even when the URL is unchanged (same-URL reload).
      const keep = nativeId !== null && existing?.nativeDocumentId === true && existing.documentId === nativeId;
      document = keep
        ? existing
        : {
            documentId: nativeId ?? this.#nextDocumentId(),
            url: details.url,
            origin: originOf(details.url),
            nativeDocumentId: nativeId !== null,
            contentReadyToken: null,
          };
    } else if (mode === "completed") {
      const keep = existing !== undefined && (nativeId === null || !existing.nativeDocumentId || existing.documentId === nativeId);
      document = keep
        ? { ...existing, url: details.url, origin: originOf(details.url) }
        : {
            documentId: nativeId ?? this.#nextDocumentId(),
            url: details.url,
            origin: originOf(details.url),
            nativeDocumentId: nativeId !== null,
            contentReadyToken: null,
          };
    } else {
      // History state updates happen inside the same document.
      const sameNative = nativeId !== null && existing?.nativeDocumentId === true && existing.documentId === nativeId;
      document =
        existing && (nativeId === null || sameNative)
          ? { ...existing, url: details.url, origin: originOf(details.url) }
          : {
              documentId: nativeId ?? this.#nextDocumentId(),
              url: details.url,
              origin: originOf(details.url),
              nativeDocumentId: nativeId !== null,
              contentReadyToken: null,
            };
    }
    this.#setDocument(tabId, frameId, document, mode === "committed" && frameId === 0);
    void this.#emitIdentityForTab(tabId, frameId).catch(() => undefined);
  }

  #isManagedTab(tabId: number): boolean {
    return this.#managedTabs.has(String(tabId));
  }

  #trackPendingRequest(key: string, entry: NetworkRequestEntry): void {
    if (!this.#pendingRequests.has(key) && this.#pendingRequests.size >= MAX_PENDING_REQUESTS) {
      const oldest = this.#pendingRequests.keys().next();
      if (!oldest.done) this.#pendingRequests.delete(oldest.value);
    }
    this.#pendingRequests.set(key, entry);
  }

  #resolveTrackedDocument(details: FirefoxWebRequestDetails): { document: FrameDocument; documentId: string } | null {
    if (typeof details.tabId !== "number" || details.tabId < 0) return null;
    const tabId = details.tabId;
    if (!this.#isManagedTab(tabId)) return null;
    if (typeof details.frameId !== "number" || !Number.isInteger(details.frameId) || details.frameId < 0) return null;
    const document = this.#getDocument(tabId, details.frameId);
    if (!document) return null;
    if (!isNativeDocumentId(details.documentId)) return null;
    if (!document.nativeDocumentId || details.documentId !== document.documentId) return null;
    const requestOrigin = requestOriginToken(details.originUrl) || requestOriginToken(details.documentUrl);
    if (requestOrigin.length === 0 || document.origin !== requestOrigin) return null;
    return { document, documentId: details.documentId };
  }

  #onSendHeaders(details: FirefoxWebRequestDetails): void {
    const resolved = this.#resolveTrackedDocument(details);
    if (!resolved || resolved.document.origin.length === 0) return;
    const tabId = details.tabId as number;
    const key = `${tabId}:${details.requestId}`;
    const entry: NetworkRequestEntry = {
      request_id: details.requestId,
      method: details.method,
      url: details.url,
      request_headers: normalizeHeaders(details.requestHeaders),
      timestamp_ms: details.timeStamp ?? Date.now(),
      document_id: resolved.documentId,
      origin: resolved.document.origin,
    };
    const existing = this.#pendingRequests.get(key);
    if (existing) {
      existing.method = entry.method;
      existing.url = entry.url;
      existing.request_headers = entry.request_headers;
      existing.document_id = entry.document_id;
      existing.origin = entry.origin;
    } else {
      this.#trackPendingRequest(key, entry);
      this.#networkBuffer(tabId).push(entry);
    }
  }

  #onHeadersReceived(details: FirefoxWebRequestDetails): void {
    const resolved = this.#resolveTrackedDocument(details);
    if (!resolved || resolved.document.origin.length === 0) return;
    const tabId = details.tabId as number;
    const key = `${tabId}:${details.requestId}`;
    let entry = this.#pendingRequests.get(key);
    if (!entry) {
      entry = {
        request_id: details.requestId,
        method: details.method,
        url: details.url,
        request_headers: normalizeHeaders(details.requestHeaders),
        timestamp_ms: details.timeStamp ?? Date.now(),
        document_id: resolved.documentId,
        origin: resolved.document.origin,
      };
      this.#trackPendingRequest(key, entry);
      this.#networkBuffer(tabId).push(entry);
    }
    if (typeof details.statusCode === "number") entry.status = details.statusCode;
    entry.response_headers = normalizeHeaders(details.responseHeaders);
  }

  #onCompleted(details: FirefoxWebRequestDetails): void {
    const tabId = details.tabId;
    if (typeof tabId !== "number" || tabId < 0) return;
    const key = `${tabId}:${details.requestId}`;
    const entry = this.#pendingRequests.get(key);
    this.#pendingRequests.delete(key);
    if (!entry) return;
    if (typeof details.statusCode === "number") entry.status = details.statusCode;
    if (details.responseHeaders) entry.response_headers = normalizeHeaders(details.responseHeaders);
  }

  #onErrorOccurred(details: FirefoxWebRequestDetails): void {
    if (typeof details.tabId !== "number" || details.tabId < 0) return;
    this.#pendingRequests.delete(`${details.tabId}:${details.requestId}`);
  }

  #handleTabRemoved(tabId: number): void {
    this.#managedTabs.delete(String(tabId));
    this.#frameDocuments.delete(tabId);
    this.#pendingNavigations.delete(tabId);
    if (this.#lastCommittedChain?.details.tabId === tabId) this.#lastCommittedChain = null;
    this.#consoleBuffers.get(tabId)?.clear();
    this.#consoleBuffers.delete(tabId);
    this.#networkBuffers.get(tabId)?.clear();
    this.#networkBuffers.delete(tabId);
    for (const key of [...this.#pendingRequests.keys()]) {
      if (key.startsWith(`${tabId}:`)) this.#pendingRequests.delete(key);
    }
    for (const key of [...this.#lastIdentityKeys.keys()]) {
      if (key.startsWith(`${tabId}:`)) this.#lastIdentityKeys.delete(key);
    }
    for (const listener of [...this.#tabClosedListeners]) {
      try {
        listener(String(tabId));
      } catch {
        // A listener failure must not break browser event handling.
      }
    }
  }

  #beginPendingNavigation(details: FirefoxWebNavigationDetails): void {
    if (details.frameId !== 0) return;
    const chains = this.#pendingNavigations.get(details.tabId) ?? [];
    chains.push({ urls: new Set([normalizeComparableUrl(details.url)]), timeStamp: typeof details.timeStamp === "number" ? details.timeStamp : 0 });
    if (chains.length > MAX_PENDING_NAVIGATIONS_PER_TAB) chains.shift();
    this.#pendingNavigations.set(details.tabId, chains);
  }

  #redirectPendingNavigation(details: FirefoxWebRequestDetails): void {
    if (details.frameId !== 0 || typeof details.tabId !== "number" || typeof details.redirectUrl !== "string") return;
    const chains = this.#pendingNavigations.get(details.tabId);
    if (!chains) return;
    const href = normalizeComparableUrl(details.url);
    for (let index = chains.length - 1; index >= 0; index--) {
      if (!chains[index]!.urls.has(href)) continue;
      chains[index]!.urls.add(normalizeComparableUrl(details.redirectUrl));
      return;
    }
  }

  #retirePendingNavigation(details: FirefoxWebNavigationDetails, reason: "committed" | "errored"): void {
    if (details.frameId !== 0) return;
    if (reason === "committed") this.#lastCommittedChain = null;
    const chains = this.#pendingNavigations.get(details.tabId);
    if (!chains) return;
    const href = normalizeComparableUrl(details.url);
    let index = chains.findIndex((chain) => chain.urls.has(href));
    if (index < 0) {
      // An unobserved redirect settled this navigation under a URL no chain recorded; retire the oldest chain that started before it.
      const settledAt = typeof details.timeStamp === "number" ? details.timeStamp : 0;
      index = chains.findIndex((chain) => chain.timeStamp === 0 || settledAt === 0 || chain.timeStamp <= settledAt);
    }
    const retired = index >= 0 ? chains.splice(index, 1)[0] : undefined;
    if (reason === "committed") this.#lastCommittedChain = retired ? { details, chain: retired } : null;
    if (chains.length === 0) this.#pendingNavigations.delete(details.tabId);
  }

  #registerListeners(): void {
    const tabs = this.#browser.tabs;
    tabs?.onRemoved?.addListener((tabId) => this.#handleTabRemoved(tabId));
    tabs?.onUpdated?.addListener((tabId, changeInfo) => {
      if (changeInfo.url !== undefined) {
        const existing = this.#getDocument(tabId, 0);
        if (!existing || existing.url !== changeInfo.url) {
          this.#setDocument(
            tabId,
            0,
            { documentId: this.#nextDocumentId(), url: changeInfo.url, origin: originOf(changeInfo.url), nativeDocumentId: false, contentReadyToken: null },
            true,
          );
        }
        void this.#emitIdentityForTab(tabId, 0).catch(() => undefined);
      } else if (changeInfo.groupId !== undefined) {
        void this.#emitIdentityForTab(tabId, 0).catch(() => undefined);
      }
    });

    const navigation = this.#browser.webNavigation;
    if (navigation?.onBeforeNavigate) {
      navigation.onBeforeNavigate.addListener((details) => this.#beginPendingNavigation(details));
      navigation.onCommitted?.addListener((details) => this.#retirePendingNavigation(details, "committed"));
      navigation.onErrorOccurred?.addListener((details) => this.#retirePendingNavigation(details, "errored"));
      this.#browser.webRequest?.onBeforeRedirect?.addListener((details) => this.#redirectPendingNavigation(details), {
        urls: ["http://*/*", "https://*/*"],
        types: ["main_frame"],
      });
    }
    navigation?.onCommitted?.addListener((details) => this.#recordNavigation(details, "committed"));
    navigation?.onCompleted?.addListener((details) => this.#recordNavigation(details, "completed"));
    navigation?.onHistoryStateUpdated?.addListener((details) => this.#recordNavigation(details, "history"));
    navigation?.onReferenceFragmentUpdated?.addListener((details) => this.#recordNavigation(details, "history"));

    const webRequest = this.#browser.webRequest;
    const filter = { urls: ["http://*/*", "https://*/*"] };
    webRequest?.onSendHeaders?.addListener(
      (details) => this.#onSendHeaders(details),
      filter,
      ["requestHeaders"],
    );
    webRequest?.onHeadersReceived?.addListener(
      (details) => this.#onHeadersReceived(details),
      filter,
      ["responseHeaders"],
    );
    webRequest?.onCompleted?.addListener((details) => this.#onCompleted(details), filter);
    webRequest?.onErrorOccurred?.addListener((details) => this.#onErrorOccurred(details), filter);

    const tabGroups = this.#browser.tabGroups;
    tabGroups?.onRemoved?.addListener((group) => {
      if (this.#ownedAkortGroupId === group.id) this.#ownedAkortGroupId = null;
    });
    tabGroups?.onUpdated?.addListener((group) => {
      if (group.title !== AKORT_TAB_GROUP_TITLE) return;
      const tabsApi = this.#browser.tabs;
      if (!tabsApi) return;
      void tabsApi
        .query({ groupId: group.id })
        .then((groupTabs) => Promise.all(groupTabs.map((tab) => (tab.id === undefined ? undefined : this.#emitIdentityForTab(tab.id, 0)))))
        .catch(() => undefined);
    });
  }

  async ensureAkortTabGroup(tabId: string): Promise<{ groupId: string; nativeGroupSupported: boolean }> {
    const numericTabId = parseTabId(tabId);
    if (numericTabId === null) throw new Error(`invalid tab id: ${tabId}`);
    const tabs = this.#requireTabs();
    this.#managedTabs.add(String(numericTabId));
    if (!this.#nativeTabGroupingSupported()) {
      const tab = await tabs.get(numericTabId);
      if (!tab) throw new Error(`tab not found: ${tabId}`);
      return { groupId: "", nativeGroupSupported: false };
    }
    const tabGroups = this.#requireTabGroups();
    const groupTabs = tabs.group;
    if (typeof groupTabs !== "function") throw new Error("browser.tabs.group is unavailable");
    const tab = await tabs.get(numericTabId);
    if (!tab) throw new Error(`tab not found: ${tabId}`);
    let groupId: number | null = null;
    if (this.#ownedAkortGroupId !== null) {
      try {
        const owned = await tabGroups.get(this.#ownedAkortGroupId);
        if (owned && owned.title === AKORT_TAB_GROUP_TITLE && (owned.windowId === undefined || tab.windowId === undefined || owned.windowId === tab.windowId)) {
          groupId = owned.id;
        } else {
          this.#ownedAkortGroupId = null;
        }
      } catch {
        this.#ownedAkortGroupId = null;
      }
    }
    if (groupId === null) {
      groupId = await groupTabs({ tabIds: [numericTabId] });
      this.#ownedAkortGroupId = groupId;
    } else if (tab.groupId !== groupId) {
      await groupTabs({ tabIds: [numericTabId], groupId });
    }
    await tabGroups.update(groupId, { title: AKORT_TAB_GROUP_TITLE, color: "yellow" });
    return { groupId: String(groupId), nativeGroupSupported: true };
  }

  async isTabInAkortGroup(tabId: string): Promise<boolean> {
    const numericTabId = parseTabId(tabId);
    if (numericTabId === null) return false;
    if (!this.#nativeTabGroupingSupported()) return false;
    const tabs = this.#browser.tabs;
    const tabGroups = this.#browser.tabGroups;
    if (!tabs || !tabGroups) return false;
    let tab: FirefoxTab | undefined;
    try {
      tab = await tabs.get(numericTabId);
    } catch {
      return false;
    }
    if (!tab || typeof tab.groupId !== "number" || tab.groupId < 0) return false;
    if (this.#ownedAkortGroupId === null || tab.groupId !== this.#ownedAkortGroupId) return false;
    try {
      const group = await tabGroups.get(tab.groupId);
      return group !== undefined && group.title === AKORT_TAB_GROUP_TITLE;
    } catch {
      return false;
    }
  }

  setManagedTabs(tabIds: ReadonlySet<string>): void {
    this.#managedTabs = new Set(tabIds);
  }

  async getActiveTab(): Promise<LiveTabIdentity | null> {
    const tabs = this.#browser.tabs;
    if (!tabs) return null;
    let candidates: FirefoxTab[] = [];
    try {
      candidates = await tabs.query({ active: true, lastFocusedWindow: true });
    } catch {
      candidates = [];
    }
    if (candidates.length === 0) {
      try {
        candidates = await tabs.query({ active: true, currentWindow: true });
      } catch {
        candidates = [];
      }
    }
    const active = candidates.find((tab) => tab.id !== undefined) ?? null;
    if (!active || active.id === undefined) return null;
    return this.getTabIdentity(String(active.id), "0");
  }

  async closeTab(tabId: string): Promise<void> {
    const numericTabId = parseTabId(tabId);
    if (numericTabId === null) throw new Error(`invalid tab id: ${tabId}`);
    const tabs = this.#requireTabs();
    await tabs.remove(numericTabId);
  }

  async getTabIdentity(tabId: string, frameId = "0"): Promise<LiveTabIdentity | null> {
    const numericTabId = parseTabId(tabId);
    const numericFrameId = parseFrameId(frameId);
    if (numericTabId === null || numericFrameId === null) return null;
    const tabs = this.#browser.tabs;
    if (!tabs) return null;
    let tab: FirefoxTab | undefined;
    try {
      tab = await tabs.get(numericTabId);
    } catch {
      return null;
    }
    if (!tab) return null;
    const url = tab.url ?? "";
    let document = this.#getDocument(numericTabId, numericFrameId);
    if (!document) {
      if (numericFrameId !== 0) return null;
      document = this.#ensureDocument(numericTabId, 0, url);
    }
    return {
      tab_id: String(tab.id ?? numericTabId),
      frame_id: String(numericFrameId),
      document_id: document.documentId,
      origin: document.origin,
      url: document.url || url,
      ...(tab.title !== undefined ? { title: tab.title } : {}),
      group_id: typeof tab.groupId === "number" && tab.groupId >= 0 ? tab.groupId : null,
      window_id: tab.windowId ?? null,
      active: tab.active ?? false,
      ...(document.contentReadyToken !== null ? { document_token: document.contentReadyToken } : {}),
      native_document_id: document.nativeDocumentId,
    };
  }

  async listTabs(): Promise<LiveTabIdentity[]> {
    const tabs = this.#browser.tabs;
    if (!tabs) return [];
    const allTabs = await tabs.query({});
    const identities = await Promise.all(
      allTabs.map((tab) => (tab.id === undefined ? Promise.resolve(null) : this.getTabIdentity(String(tab.id), "0"))),
    );
    return identities.filter((identity): identity is LiveTabIdentity => identity !== null);
  }

  async createTab(url: string): Promise<LiveTabIdentity> {
    const tabs = this.#requireTabs();
    const tab = await tabs.create({ url, active: false });
    if (tab.id === undefined) throw new Error("created tab has no id");
    this.#setDocument(
      tab.id,
      0,
      { documentId: this.#nextDocumentId(), url: tab.url ?? url, origin: originOf(tab.url ?? url), nativeDocumentId: false, contentReadyToken: null },
      true,
    );
    const identity = await this.getTabIdentity(String(tab.id), "0");
    if (!identity) throw new Error(`created tab not found: ${tab.id}`);
    return identity;
  }

  async navigateTab(tabId: string, url: string, signal: AbortSignal): Promise<LiveTabIdentity> {
    if (signal.aborted) throw new ProtocolError("stopped", "Call aborted");
    const numericTabId = parseTabId(tabId);
    if (numericTabId === null) throw new Error(`invalid tab id: ${tabId}`);
    if (this.#navigatingTabs.has(numericTabId)) {
      throw new ProtocolError("internal", "Another navigation is already in flight on this tab");
    }
    this.#navigatingTabs.add(numericTabId);
    try {
      return await this.#navigateTabExclusive(tabId, numericTabId, url, signal);
    } finally {
      this.#navigatingTabs.delete(numericTabId);
    }
  }

  async #navigateTabExclusive(tabId: string, numericTabId: number, url: string, signal: AbortSignal): Promise<LiveTabIdentity> {
    const tabs = this.#requireTabs();
    const navigation = this.#browser.webNavigation;
    if (!navigation?.onCommitted) {
      const tab = await raceAbort(tabs.update(numericTabId, { url }), signal);
      const targetUrl = tab.url ?? url;
      this.#setDocument(
        numericTabId,
        0,
        { documentId: this.#nextDocumentId(), url: targetUrl, origin: originOf(targetUrl), nativeDocumentId: false, contentReadyToken: null },
        true,
      );
      const identity = await this.getTabIdentity(String(numericTabId), "0");
      if (!identity) throw new Error(`tab not found: ${tabId}`);
      this.#emitTabChanged(identity);
      return identity;
    }

    let completedDetails: FirefoxWebNavigationDetails | null = null;
    let failure: ProtocolError | null = null;
    let settle: (() => void) | null = null;
    const finished = new Promise<void>((resolve) => {
      settle = resolve;
    });
    const finish = (): void => {
      const resolve = settle;
      settle = null;
      resolve?.();
    };
    const targetHref = normalizeComparableUrl(url);
    const isTopFrame = (details: { tabId?: number; frameId?: number }): boolean => details.tabId === numericTabId && details.frameId === 0;
    const isTargetTopFrame = (details: FirefoxWebNavigationDetails): boolean => isTopFrame(details) && normalizeComparableUrl(details.url) === targetHref;
    const attributesNavigation = typeof navigation.onBeforeNavigate?.addListener === "function";
    const expectedUrls = new Set<string>([targetHref]);
    const existingTab = await raceAbort(tabs.get(numericTabId), signal);
    const priorChains = new Set<PendingNavigationChain>(this.#pendingNavigations.get(numericTabId) ?? []);
    let pendingTabUrl: string | null = null;
    if (typeof existingTab?.pendingUrl === "string") {
      const existingPendingHref = normalizeComparableUrl(existingTab.pendingUrl);
      if (existingPendingHref !== targetHref && ![...priorChains].some((chain) => chain.urls.has(existingPendingHref))) pendingTabUrl = existingPendingHref;
    }
    const redirects = attributesNavigation ? this.#browser.webRequest?.onBeforeRedirect : undefined;
    const tracksRedirects = typeof redirects?.addListener === "function";
    const baselineDocId = this.#getDocument(numericTabId, 0)?.documentId;
    // Commits or errors from a navigation already pending before ours must not settle this call.
    let navigationArmed = false;
    let armedTimestamp = 0;
    const predatesArming = (details: FirefoxWebNavigationDetails): boolean =>
      typeof details.timeStamp === "number" && armedTimestamp > 0 && details.timeStamp < armedTimestamp;
    const onBeforeNavigate = (details: FirefoxWebNavigationDetails): void => {
      if (!isTopFrame(details)) return;
      const eventHref = normalizeComparableUrl(details.url);
      if (!navigationArmed) {
        if (eventHref !== targetHref) {
          const newestChain = this.#pendingNavigations.get(numericTabId)?.at(-1);
          if (newestChain) priorChains.add(newestChain);
          return;
        }
        navigationArmed = true;
        armedTimestamp = typeof details.timeStamp === "number" ? details.timeStamp : 0;
        return;
      }
      if (eventHref === targetHref) return;
      failure = new ProtocolError("identity_mismatch", "Navigation was superseded by another navigation");
      finish();
    };
    const onBeforeRedirect = (details: FirefoxWebRequestDetails): void => {
      if (!navigationArmed || !isTopFrame(details) || typeof details.redirectUrl !== "string") return;
      if (expectedUrls.has(normalizeComparableUrl(details.url))) expectedUrls.add(normalizeComparableUrl(details.redirectUrl));
    };
    const onCommitted = (details: FirefoxWebNavigationDetails): void => {
      if (!navigationArmed || !isTopFrame(details) || predatesArming(details)) return;
      if (isNativeDocumentId(details.documentId) && details.documentId === baselineDocId) return;
      if (this.#lastCommittedChain?.details === details && priorChains.has(this.#lastCommittedChain.chain)) return;
      const eventHref = normalizeComparableUrl(details.url);
      if (pendingTabUrl !== null && eventHref === pendingTabUrl && !expectedUrls.has(eventHref)) {
        pendingTabUrl = null;
        return;
      }
      if (tracksRedirects && !expectedUrls.has(eventHref)) return;
      completedDetails = details;
      finish();
    };
    const onErrorOccurred = (details: FirefoxWebNavigationDetails): void => {
      if (pendingTabUrl !== null && isTopFrame(details) && typeof details.url === "string" && normalizeComparableUrl(details.url) === pendingTabUrl) pendingTabUrl = null;
      if (!navigationArmed || !isTopFrame(details) || predatesArming(details)) return;
      if (details.url && !expectedUrls.has(normalizeComparableUrl(details.url))) return;
      failure = new ProtocolError("tool_unavailable", `navigation to ${url} failed: ${details.error ?? "unknown"}`);
      finish();
    };
    const onReferenceFragmentUpdated = (details: FirefoxWebNavigationDetails): void => {
      if (!isTargetTopFrame(details)) return;
      completedDetails = details;
      finish();
    };
    const onAbort = (): void => {
      const reason = abortReason(signal);
      failure = reason instanceof ProtocolError ? reason : new ProtocolError("stopped", reason instanceof Error ? reason.message : "Call aborted");
      finish();
    };
    let timeout: ReturnType<typeof setTimeout> | undefined;
    const timeoutDone = new Promise<never>((_, reject) => {
      timeout = setTimeout(
        () => reject(new ProtocolError("tool_unavailable", `navigation to ${url} did not commit within ${NAVIGATION_COMMIT_TIMEOUT_MS}ms`)),
        NAVIGATION_COMMIT_TIMEOUT_MS,
      );
    });
    timeoutDone.catch(() => undefined);

    const unsubscribers: Array<() => void> = [];
    try {
      unsubscribers.push(
        subscribeEvent(navigation.onBeforeNavigate, onBeforeNavigate),
        subscribeEvent(navigation.onCommitted, onCommitted),
        subscribeEvent(navigation.onReferenceFragmentUpdated, onReferenceFragmentUpdated),
        subscribeEvent(navigation.onErrorOccurred, onErrorOccurred),
        subscribeEvent(tabs.onRemoved, (removedTabId) => {
          if (removedTabId !== numericTabId) return;
          failure = new ProtocolError("identity_mismatch", `tab ${tabId} closed during navigation`);
          finish();
        }),
      );
      if (tracksRedirects && redirects) {
        redirects.addListener(onBeforeRedirect, { urls: ["http://*/*", "https://*/*"], tabId: numericTabId, types: ["main_frame"] });
        unsubscribers.push(() => redirects.removeListener(onBeforeRedirect));
      }
      signal.addEventListener("abort", onAbort, { once: true });
      unsubscribers.push(() => signal.removeEventListener("abort", onAbort));
      const update = raceAbort(tabs.update(numericTabId, { url }), signal);
      if (!attributesNavigation) navigationArmed = true;
      await Promise.race([update, timeoutDone]);
      await Promise.race([finished, timeoutDone]);
      if (failure !== null) throw failure;
      if (completedDetails === null) throw new ProtocolError("tool_unavailable", `navigation to ${url} committed without details`);
      const identity = await this.getTabIdentity(String(numericTabId), "0");
      if (!identity) throw new Error(`tab not found: ${tabId}`);
      const completedDocumentId = (completedDetails as FirefoxWebNavigationDetails).documentId;
      if (isNativeDocumentId(completedDocumentId) && identity.document_id !== completedDocumentId) {
        throw new ProtocolError("identity_mismatch", `navigation committed ${completedDocumentId}, current is ${identity.document_id}`);
      }
      this.#emitTabChanged(identity);
      return identity;
    } catch (error) {
      if (signal.aborted) throw new ProtocolError("stopped", "Call aborted");
      throw error;
    } finally {
      if (timeout !== undefined) clearTimeout(timeout);
      for (const unsubscribe of unsubscribers.splice(0)) unsubscribe();
    }
  }

  async resizeWindow(tabId: string, width: number, height: number, signal?: AbortSignal): Promise<{ width: number; height: number }> {
    if (signal?.aborted) throw new ProtocolError("stopped", "Call aborted");
    const numericTabId = parseTabId(tabId);
    if (numericTabId === null) throw new Error(`invalid tab id: ${tabId}`);
    const tabs = this.#requireTabs();
    const windows = this.#requireWindows();
    const tab = await tabs.get(numericTabId);
    if (signal?.aborted) throw new ProtocolError("stopped", "Call aborted");
    if (!tab || typeof tab.windowId !== "number") throw new Error(`tab has no window: ${tabId}`);
    const updated = await windows.update(tab.windowId, { width, height });
    if (signal?.aborted) throw new ProtocolError("stopped", "Call aborted");
    return {
      width: updated?.width ?? width,
      height: updated?.height ?? height,
    };
  }

  async captureScreenshot(
    tabId: string,
    options?: ScreenshotOptions,
    signal?: AbortSignal,
    expectedDocumentId?: string,
  ): Promise<Screenshot> {
    const checkAborted = (): void => {
      if (signal?.aborted) throw new ProtocolError("stopped", "Call aborted");
    };
    checkAborted();
    const numericTabId = parseTabId(tabId);
    if (numericTabId === null) throw new Error(`invalid tab id: ${tabId}`);
    const tabs = this.#requireTabs();
    const tab = await tabs.get(numericTabId);
    checkAborted();
    if (!tab) throw new Error(`tab not found: ${tabId}`);
    const beforeDocument = this.#getDocument(numericTabId, 0);
    if (expectedDocumentId !== undefined && beforeDocument?.documentId !== expectedDocumentId) {
      throw new ProtocolError(
        "identity_mismatch",
        `screenshot document mismatch: expected ${expectedDocumentId}, current is ${beforeDocument?.documentId ?? "none"}`,
      );
    }
    const format = options?.format === "jpeg" ? "jpeg" : "png";
    const captureOptions: { format: "png" | "jpeg"; quality?: number } = { format };
    if (typeof options?.quality === "number") captureOptions.quality = options.quality;

    const navigation = this.#browser.webNavigation;
    let invalidated = false;
    const unsubscribers: Array<() => void> = [
      subscribeEvent(navigation?.onCommitted, (details) => {
        if (details.tabId === numericTabId && details.frameId === 0) invalidated = true;
      }),
      subscribeEvent(tabs.onRemoved, (removedTabId) => {
        if (removedTabId === numericTabId) invalidated = true;
      }),
    ];

    const useCaptureTab = typeof tabs.captureTab === "function";
    let dataUrl: string;
    let beforeUrl = "";
    const windowId = tab.windowId;
    try {
      if (!useCaptureTab) {
        if (typeof tabs.captureVisibleTab !== "function") throw new Error("browser.tabs.captureVisibleTab is unavailable");
        if (typeof windowId !== "number") throw new Error(`tab has no window: ${tabId}`);
        if (tab.active === false) {
          await tabs.update(numericTabId, { active: true });
          checkAborted();
        }
        const beforeActive = (await tabs.query({ active: true, windowId })).find((candidate) => candidate.id === numericTabId);
        checkAborted();
        if (!beforeActive) throw new ProtocolError("identity_mismatch", `tab ${tabId} is not the active tab in window ${windowId}`);
        beforeUrl = beforeActive.url ?? "";
        unsubscribers.push(
          subscribeEvent(tabs.onActivated, (activeInfo) => {
            if (activeInfo.windowId === windowId && activeInfo.tabId !== numericTabId) invalidated = true;
          }),
        );
        dataUrl = await tabs.captureVisibleTab(windowId, captureOptions);
      } else {
        dataUrl = await tabs.captureTab!(numericTabId, captureOptions);
      }
      checkAborted();
      if (invalidated) {
        throw new ProtocolError("identity_mismatch", `tab ${tabId} navigated or closed during screenshot`);
      }
      if (!useCaptureTab) {
        const afterActive = (await tabs.query({ active: true, windowId })).find((candidate) => candidate.id === numericTabId);
        checkAborted();
        if (!afterActive) throw new ProtocolError("identity_mismatch", `active tab changed during screenshot in window ${windowId}`);
        if ((afterActive.url ?? "") !== beforeUrl) {
          throw new ProtocolError("identity_mismatch", `tab ${tabId} navigated during screenshot`);
        }
      }
      const afterDocument = this.#getDocument(numericTabId, 0);
      if (afterDocument && beforeDocument && afterDocument.documentId !== beforeDocument.documentId) {
        throw new ProtocolError("identity_mismatch", `tab ${tabId} document changed during screenshot`);
      }
      if (expectedDocumentId !== undefined && afterDocument?.documentId !== expectedDocumentId) {
        throw new ProtocolError(
          "identity_mismatch",
          `screenshot document mismatch after capture: expected ${expectedDocumentId}, current is ${afterDocument?.documentId ?? "none"}`,
        );
      }
    } finally {
      for (const unsubscribe of unsubscribers.splice(0)) unsubscribe();
    }
    const marker = "base64,";
    const markerIndex = dataUrl.indexOf(marker);
    const dataBase64 = markerIndex >= 0 ? dataUrl.slice(markerIndex + marker.length) : dataUrl;
    return {
      mime_type: format === "jpeg" ? "image/jpeg" : "image/png",
      data_base64: dataBase64,
    };
  }

  async sendContentMessage<T = unknown>(
    tabId: string,
    frameId: string,
    message: unknown,
    signal: AbortSignal,
    expectedDocumentId?: string,
  ): Promise<T> {
    if (signal.aborted) throw abortReason(signal);
    const numericTabId = parseTabId(tabId);
    const numericFrameId = parseFrameId(frameId);
    if (numericTabId === null) throw new Error(`invalid tab id: ${tabId}`);
    if (numericFrameId === null) throw new Error(`invalid frame id: ${frameId}`);
    const tabs = this.#requireTabs();
    const document = this.#getDocument(numericTabId, numericFrameId);
    if (expectedDocumentId !== undefined && document?.documentId !== expectedDocumentId) {
      throw new ProtocolError(
        "identity_mismatch",
        `content document mismatch: expected ${expectedDocumentId}, current is ${document?.documentId ?? "none"}`,
      );
    }
    const options: { frameId: number; documentId?: string } = { frameId: numericFrameId };
    if (document?.nativeDocumentId === true) options.documentId = expectedDocumentId ?? document.documentId;
    const response = await raceAbort(tabs.sendMessage(numericTabId, message, options), signal);
    return response as T;
  }

  async executePageScript(
    tabId: string,
    frameId: string,
    documentId: string,
    code: string,
    signal: AbortSignal,
    bindingId?: string,
  ): Promise<unknown> {
    if (signal.aborted) throw new ProtocolError("stopped", "Call aborted");
    const numericTabId = parseTabId(tabId);
    const numericFrameId = parseFrameId(frameId);
    if (numericTabId === null) throw new Error(`invalid tab id: ${tabId}`);
    if (numericFrameId === null) throw new Error(`invalid frame id: ${frameId}`);
    if (documentId.length === 0) throw new Error("document id is required");
    const current = this.#getDocument(numericTabId, numericFrameId);
    if (!current) throw new ProtocolError("identity_mismatch", `script document mismatch: no tracked document for ${tabId}:${frameId}`);
    if (!current.nativeDocumentId) {
      throw new ProtocolError("tool_unavailable", "Atomic documentId pinning unavailable on this Firefox version");
    }
    if (current.documentId !== documentId) {
      throw new ProtocolError(
        "identity_mismatch",
        `script document mismatch: expected ${documentId}, current is ${current.documentId}`,
      );
    }
    const scripting = this.#requireScripting();
    if (signal.aborted) throw new ProtocolError("stopped", "Call aborted");
    const abortEventName = `__akort_abort_${generateId("script")}`;
    const dispatchAbortInPage = (): void => {
      void scripting
        .executeScript({
          target: { tabId: numericTabId, documentIds: [documentId] },
          func: dispatchAbort,
          args: [abortEventName],
          world: "MAIN",
        })
        .catch(() => undefined);
    };
    signal.addEventListener("abort", dispatchAbortInPage, { once: true });
    let results: FirefoxInjectionResult[];
    try {
      results = await raceAbort(
        scripting.executeScript({
          target: { tabId: numericTabId, documentIds: [documentId] },
          func: runPageSource,
          args: [code, abortEventName, bindingStopEventName(bindingId ?? documentId)],
          world: "MAIN",
        }),
        signal,
      );
    } catch (error) {
      if (signal.aborted) throw new ProtocolError("stopped", "Call aborted");
      throw error;
    } finally {
      signal.removeEventListener("abort", dispatchAbortInPage);
    }
    if (signal.aborted) throw new ProtocolError("stopped", "Call aborted");
    if (results.length === 0) throw new Error("script execution returned no result");
    const result = results[0];
    if (!result) throw new Error("script execution returned no result");
    if (result.error !== undefined) {
      const message =
        result.error instanceof Error
          ? result.error.message
          : isRecord(result.error) && typeof result.error.message === "string"
            ? result.error.message
            : String(result.error);
      throw new Error(message);
    }
    if (result.frameId !== undefined && result.frameId !== numericFrameId) {
      throw new Error(`script frame mismatch: expected ${numericFrameId}, got ${result.frameId}`);
    }
    if (result.documentId !== undefined && result.documentId !== documentId) {
      throw new Error(`script document mismatch: expected ${documentId}, got ${result.documentId}`);
    }
    return result.result ?? null;
  }

  async abortDocumentScripts(tabId: string, documentId: string, bindingId?: string): Promise<void> {
    const numericTabId = parseTabId(tabId);
    if (numericTabId === null) throw new Error(`invalid tab id: ${tabId}`);
    const frames = this.#frameDocuments.get(numericTabId)?.values() ?? [];
    const tracked = [...frames].some((document) => document.nativeDocumentId === true && document.documentId === documentId);
    if (!tracked) return;
    await this.#requireScripting().executeScript({
      target: { tabId: numericTabId, documentIds: [documentId] },
      func: dispatchAbort,
      args: [bindingStopEventName(bindingId ?? documentId)],
      world: "MAIN",
    });
  }

  async installConsoleHook(tabId: string, frameId: string, documentId: string, channelToken: string): Promise<void> {
    const numericTabId = parseTabId(tabId);
    const numericFrameId = parseFrameId(frameId);
    if (numericTabId === null) throw new Error(`invalid tab id: ${tabId}`);
    if (numericFrameId === null) throw new Error(`invalid frame id: ${frameId}`);
    const current = this.#getDocument(numericTabId, numericFrameId);
    if (!current) throw new ProtocolError("identity_mismatch", `console hook document mismatch: no tracked document for ${tabId}:${frameId}`);
    if (current.documentId !== documentId) {
      throw new ProtocolError(
        "identity_mismatch",
        `console hook document mismatch: expected ${documentId}, current is ${current.documentId}`,
      );
    }
    if (current.nativeDocumentId !== true) {
      throw new ProtocolError("tool_unavailable", "Atomic documentId pinning unavailable for console hook");
    }
    const scripting = this.#requireScripting();
    const results = await scripting.executeScript({
      target: { tabId: numericTabId, documentIds: [documentId] },
      func: installMainConsoleBridge,
      args: [channelToken],
      world: "MAIN",
    });
    const failure = results[0]?.error;
    if (failure !== undefined) {
      throw new Error(
        failure instanceof Error ? failure.message : isRecord(failure) && typeof failure.message === "string" ? failure.message : String(failure),
      );
    }
  }

  recordContentReady(
    tabId: string | number,
    frameId: string | number,
    token: string,
    origin: string,
    senderDocumentId?: string,
  ): void {
    const numericTabId = parseTabId(String(tabId));
    const numericFrameId = parseFrameId(String(frameId));
    if (numericTabId === null || numericFrameId === null) return;
    if (typeof token !== "string" || token.length === 0) return;
    const tracked = this.#getDocument(numericTabId, numericFrameId);
    if (!tracked) return;
    if (senderDocumentId !== undefined && tracked.documentId !== senderDocumentId) return;
    if (typeof origin === "string" && origin.length > 0 && origin !== tracked.origin) return;
    if (tracked.nativeDocumentId !== true && tracked.contentReadyToken !== null && tracked.contentReadyToken !== token) {
      // A new content-script instance without a native documentId means a same-origin reload replaced the document.
      this.#setDocument(
        numericTabId,
        numericFrameId,
        { ...tracked, documentId: this.#nextDocumentId(), contentReadyToken: token },
        numericFrameId === 0,
      );
    } else {
      tracked.contentReadyToken = token;
    }
    void this.#emitIdentityForTab(numericTabId, numericFrameId).catch(() => undefined);
  }

  recordConsoleEntry(tabId: string | number, entry: ConsoleEntry): void {
    const numericTabId = parseTabId(String(tabId));
    if (numericTabId === null) return;
    const document = this.#getDocument(numericTabId, 0);
    const normalized: ConsoleEntry = {
      level: entry.level,
      text: entry.text,
      timestamp_ms: entry.timestamp_ms,
      document_id: entry.document_id || document?.documentId || "",
      origin: entry.origin || document?.origin || "",
    };
    this.#consoleBuffer(numericTabId).push(normalized);
  }

  async getConsoleMessages(tabId: string, limit?: number): Promise<ConsoleEntry[]> {
    const numericTabId = parseTabId(tabId);
    if (numericTabId === null) return [];
    return this.#consoleBuffers.get(numericTabId)?.snapshot(limit).map((entry) => ({ ...entry })) ?? [];
  }

  async getNetworkRequests(tabId: string, limit?: number): Promise<NetworkRequestEntry[]> {
    const numericTabId = parseTabId(tabId);
    if (numericTabId === null) return [];
    return this.#networkBuffers.get(numericTabId)?.snapshot(limit).map(cloneNetworkEntry) ?? [];
  }

  onTabChanged(cb: (tab: LiveTabIdentity) => void): () => void {
    this.#tabChangedListeners.add(cb);
    return () => {
      this.#tabChangedListeners.delete(cb);
    };
  }

  onTabClosed(cb: (tabId: string) => void): () => void {
    this.#tabClosedListeners.add(cb);
    return () => {
      this.#tabClosedListeners.delete(cb);
    };
  }

  onStopRequested(cb: (tabId: string) => void): () => void {
    this.#stopRequestedListeners.add(cb);
    return () => {
      this.#stopRequestedListeners.delete(cb);
    };
  }

  emitStopRequested(tabId: string | number): void {
    const id = String(tabId);
    for (const listener of [...this.#stopRequestedListeners]) {
      try {
        listener(id);
      } catch {
        // A listener failure must not break browser event handling.
      }
    }
  }
}

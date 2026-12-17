// SPDX-License-Identifier: AGPL-3.0-only
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import type { ChildProcess } from "node:child_process";
import { spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import path from "node:path";
import {
  StdioNativePort,
  removeDirectory,
  spawnRawFakeHost,
  tempDirectory,
  type RawFakeHost,
} from "./fake-host";
import { createExtensionRuntime } from "../src/core/runtime";
import type {
  BrowserPlatform,
  ConsoleEntry,
  ContentToolRequest,
  LiveTabIdentity,
  NativePort,
  NetworkRequestEntry,
  Screenshot,
} from "../src/core/platform";
import {
  AKORT_TAB_GROUP_COLOR_HEX,
  AKORT_TAB_GROUP_TITLE,
  MAX_FRAME_BYTES,
  ProtocolError,
  validateBindingIdentity,
  type BindingIdentity,
} from "../src/core/protocol";
import { REDACTED_VALUE } from "../src/core/tools";

interface BuildModule {
  buildAll(options?: { outDir?: string }): Promise<{ version: string; targets: Array<{ browser: string }> }>;
}

async function runBuildAll(outDir?: string): Promise<void> {
  const buildModule = (await import("../scripts/build.mjs" as string)) as BuildModule;
  await buildModule.buildAll(outDir ? { outDir } : undefined);
}

const utf8Encoder = new TextEncoder();

const rawFrame = (message: unknown): Uint8Array => {
  const payload = utf8Encoder.encode(JSON.stringify(message));
  const frame = new Uint8Array(4 + payload.length);
  new DataView(frame.buffer).setUint32(0, payload.length, true);
  frame.set(payload, 4);
  return frame;
};

const helloFrame = { v: 1, id: "h1", type: "hello", extension_version: "0.1.0", browser: "chrome" };
const bindIdentity = {
  actor_id: "actor-1",
  mission_id: "mission-1",
  profile_id: "profile-1",
  tab_id: "12",
  frame_id: "0",
  document_id: "doc-1",
  origin: "https://example.com",
  attachment: "akort_tab_group",
} as const;

const EXPECTED_CHROME_EXTENSION_ID = "dhcbjkppikladebcoffmoffmklanlabh";

async function rawAsk(host: RawFakeHost, message: unknown): Promise<Record<string, unknown>> {
  host.sendRaw(JSON.stringify(message));
  return (await host.readMessage()) as Record<string, unknown>;
}

describe("Suite A: stdio framed fake host", () => {
  it("round-trips hello, bind, invoke, stop, stopped rejection and unbind with 4-byte LE frames", async () => {
    const host = spawnRawFakeHost();
    try {
      const preflight = spawnRawFakeHost();
      try {
        const beforeHello = await rawAsk(preflight, {
          v: 1,
          id: "pre",
          type: "invoke",
          call_id: "call-early",
          tool: "read_page",
          arguments: {},
          binding: { ...bindIdentity, binding_id: "bind-1" },
        });
        expect(beforeHello).toMatchObject({ v: 1, id: "pre", type: "error", code: "not_bound" });
      } finally {
        preflight.close();
      }

      const helloReply = await rawAsk(host, helloFrame);
      expect(helloReply).toEqual({
        v: 1,
        id: "h1",
        type: "hello",
        host_version: "0.1.0-fake",
        protocol_version: 1,
        daemon_connected: true,
      });

      const bindReply = await rawAsk(host, { v: 1, id: "b1", type: "bind", binding: bindIdentity });
      expect(bindReply).toMatchObject({
        v: 1,
        id: "b1",
        type: "result",
        outcome: "ok",
        receipt: { binding_id: "bind-1", status: "bound" },
        binding: { ...bindIdentity, binding_id: "bind-1", external_origin_approval: "not_required" },
      });
      const binding = bindReply.binding as BindingIdentity;

      const invokeReply = await rawAsk(host, {
        v: 1,
        id: "i1",
        type: "invoke",
        call_id: "call-1",
        tool: "read_page",
        arguments: {},
        binding,
      });
      expect(invokeReply).toMatchObject({
        v: 1,
        id: "i1",
        type: "result",
        call_id: "call-1",
        outcome: "ok",
        result: { ok: true, tool: "read_page" },
        binding,
      });

      const approvalReply = await rawAsk(host, {
        v: 1,
        id: "i2",
        type: "invoke",
        call_id: "call-2",
        tool: "navigate",
        arguments: { simulate_external_origin: true, target_origin: "https://external.example" },
        binding,
      });
      expect(approvalReply).toMatchObject({
        v: 1,
        id: "i2",
        type: "result",
        call_id: "call-2",
        outcome: "approval_request",
        approval_request: {
          kind: "browser_origin_approval",
          target_origin: "https://external.example",
          tool: "navigate",
          binding_id: "bind-1",
        },
      });

      const mismatchReply = await rawAsk(host, {
        v: 1,
        id: "i3",
        type: "invoke",
        call_id: "call-3",
        tool: "read_page",
        arguments: {},
        binding: { ...binding, document_id: "doc-other" },
      });
      expect(mismatchReply).toMatchObject({ v: 1, id: "i3", type: "error", code: "identity_mismatch" });

      const stopReply = await rawAsk(host, { v: 1, id: "s1", type: "stop", binding });
      expect(stopReply).toMatchObject({ v: 1, id: "s1", type: "result", outcome: "ok", stopped: true, binding });

      const stoppedInvoke = await rawAsk(host, {
        v: 1,
        id: "i4",
        type: "invoke",
        call_id: "call-4",
        tool: "read_page",
        arguments: {},
        binding,
      });
      expect(stoppedInvoke).toMatchObject({ v: 1, id: "i4", type: "error", code: "stopped" });

      const unbindReply = await rawAsk(host, { v: 1, id: "u1", type: "unbind", binding_id: binding.binding_id });
      expect(unbindReply).toMatchObject({
        v: 1,
        id: "u1",
        type: "result",
        outcome: "ok",
        receipt: { binding_id: "bind-1", status: "unbound" },
      });

      const missingUnbind = await rawAsk(host, { v: 1, id: "u2", type: "unbind", binding_id: "bind-1" });
      expect(missingUnbind).toMatchObject({ v: 1, id: "u2", type: "error", code: "not_bound" });
    } finally {
      host.close();
    }
  });

  it("rejects unsupported versions, bad JSON, unknown fields and oversized frames over stdio", async () => {
    const versionHost = spawnRawFakeHost();
    try {
      versionHost.sendRaw(JSON.stringify({ v: 2, id: "v2", type: "hello", extension_version: "0.1.0", browser: "chrome" }));
      const reply = await versionHost.readMessage();
      expect(reply).toMatchObject({ v: 1, id: "v2", type: "error", code: "unsupported_version" });
      const exit = await versionHost.waitForExit();
      expect(exit.code).toBe(0);
    } finally {
      versionHost.close();
    }

    const jsonHost = spawnRawFakeHost();
    try {
      jsonHost.sendRaw(JSON.stringify(helloFrame));
      expect(await jsonHost.readMessage()).toMatchObject({ v: 1, id: "h1", type: "hello" });
      jsonHost.sendRaw("{not-json");
      expect(await jsonHost.readMessage()).toMatchObject({ v: 1, type: "error", code: "bad_json" });
      jsonHost.sendRaw(JSON.stringify({ ...helloFrame, id: "u1", extra_field: true }));
      expect(await jsonHost.readMessage()).toMatchObject({ v: 1, id: "u1", type: "error", code: "bad_json" });
      const bindReply = await rawAsk(jsonHost, { v: 1, id: "b1", type: "bind", binding: bindIdentity });
      expect(bindReply).toMatchObject({ outcome: "ok" });
      jsonHost.sendRawWithLength(MAX_FRAME_BYTES + 1);
      expect(await jsonHost.readMessage()).toMatchObject({ v: 1, type: "error", code: "frame_too_large" });
      const exit = await jsonHost.waitForExit();
      expect(exit.code).toBe(0);
    } finally {
      jsonHost.close();
    }
  });

  it("writes frames with a 4-byte little-endian header", async () => {
    const host = spawnRawFakeHost();
    try {
      host.sendRaw(JSON.stringify(helloFrame));
      const frame = await host.readFrame();
      const bytes = Buffer.from(frame.raw, "utf8");
      const header = Buffer.alloc(4);
      header.writeUInt32LE(bytes.length, 0);
      expect(frame.message).toMatchObject({ type: "hello", protocol_version: 1 });
      expect(rawFrame(JSON.parse(frame.raw)).length).toBe(4 + bytes.length);
    } finally {
      host.close();
    }
  });

  it("replaces oversized outgoing frames with a compact frame_too_large error", async () => {
    const { runtime, platform, ports } = await startRuntimeWithTab();
    try {
      const port = ports[0]!;
      const messages: unknown[] = [];
      port.onMessage((message) => messages.push(message));
      const oversizedDetail = { blob: "x".repeat(MAX_FRAME_BYTES) };
      const reply = await port.control({
        action: "host_event",
        event: "tab_changed",
        binding: {
          binding_id: "bind-oversize",
          actor_id: "actor-1",
          mission_id: "mission-1",
          profile_id: "profile-1",
          tab_id: "12",
          frame_id: "0",
          document_id: "doc-oversize",
          origin: "https://example.com",
        },
        detail: oversizedDetail,
      });
      expect(reply.ok).toBe(true);
      await waitUntil(() =>
        messages.some(
          (message) =>
            typeof message === "object" &&
            message !== null &&
            (message as Record<string, unknown>).type === "error" &&
            (message as Record<string, unknown>).code === "frame_too_large",
        ),
      );
      const errorMessage = messages.find(
        (message) =>
          typeof message === "object" &&
          message !== null &&
          (message as Record<string, unknown>).type === "error" &&
          (message as Record<string, unknown>).code === "frame_too_large",
      ) as Record<string, unknown>;
      expect(errorMessage.message).toContain(String(MAX_FRAME_BYTES));
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.invalid_replies).toEqual([]);
      void platform;
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });
});

interface TestPlatform extends BrowserPlatform {
  tabs: Map<string, LiveTabIdentity>;
  grouped: Set<string>;
  activeTabId: string | null;
  managedTabIds: Set<string>;
  createdUrls: string[];
  navigateUrls: Array<{ tabId: string; url: string }>;
  contentRequests: Array<{ tabId: string; frameId: string; message: unknown; signal: AbortSignal }>;
  contentAborts: string[];
  stopListeners: Set<(tabId: string) => void>;
  tabChangedListeners: Set<(tab: LiveTabIdentity) => void>;
  networkEntries: NetworkRequestEntry[];
  closedTabIds: string[];
  documentScriptAborts: Array<{ tabId: string; documentId: string; bindingId?: string }>;
  isTabInAkortGroupGate: Promise<void> | null;
  getTabIdentityGate: Promise<void> | null;
  createTabGate: Promise<void> | null;
  attachmentChecks: number;
  identityChecks: number;
  emitTabChanged(tab: LiveTabIdentity): void;
  emitStopRequested(tabId: string): void;
}

interface TestPlatformOptions {
  activeTabId?: string | null;
  // When true, navigate emits a live tab_changed event for the new document before resolving.
  emitTabChangedOnNavigate?: boolean;
  // When true, resizeWindow and captureScreenshot stay pending until aborted.
  abortableCalls?: boolean;
  // When false STOP_BANNER_SHOW rejects, modeling a document with no content script.
  mountBanner?: boolean;
  // Runs after navigateTab commits, before returning the landed identity to tabs_create.
  onNavigateLanded?: (tab: LiveTabIdentity, platform: TestPlatform) => void;
}

function createTestPlatform(portFactory: (hostName: string) => NativePort, options: TestPlatformOptions = {}): TestPlatform {
  const tabs = new Map<string, LiveTabIdentity>();
  const grouped = new Set<string>();
  const managedTabIds = new Set<string>();
  const createdUrls: string[] = [];
  const navigateUrls: Array<{ tabId: string; url: string }> = [];
  const contentRequests: Array<{ tabId: string; frameId: string; message: unknown; signal: AbortSignal }> = [];
  const contentAborts: string[] = [];
  const stopListeners = new Set<(tabId: string) => void>();
  const tabChangedListeners = new Set<(tab: LiveTabIdentity) => void>();
  const networkEntries: NetworkRequestEntry[] = [];
  const closedTabIds: string[] = [];
  const documentScriptAborts: Array<{ tabId: string; documentId: string; bindingId?: string }> = [];

  const ensureTab = (tabId: string): LiveTabIdentity => {
    let tab = tabs.get(tabId);
    if (!tab) {
      tab = {
        tab_id: tabId,
        frame_id: "0",
        document_id: "doc-1",
        origin: "https://example.com",
        url: "https://example.com/page",
        title: "Example",
        document_token: `doc-token-${tabId}`,
      };
      tabs.set(tabId, tab);
    }
    if (tab.document_token === undefined) {
      tab.document_token = `doc-token-${tabId}-${tab.document_id}`;
    }
    return tab;
  };

  const documentTokenFor = (tabId: string): string => ensureTab(tabId).document_token as string;

  const platform: TestPlatform = {
    browser: "chrome",
    extensionVersion: "0.1.0",
    profileId: "profile-1",
    tabs,
    grouped,
    activeTabId: options.activeTabId ?? null,
    managedTabIds,
    createdUrls,
    navigateUrls,
    contentRequests,
    contentAborts,
    stopListeners,
    tabChangedListeners,
    networkEntries,
    closedTabIds,
    documentScriptAborts,
    isTabInAkortGroupGate: null,
    getTabIdentityGate: null,
    createTabGate: null,
    attachmentChecks: 0,
    identityChecks: 0,
    connectNative: (hostName) => portFactory(hostName),
    getTabIdentity: async (tabId) => {
      if (platform.getTabIdentityGate !== null) await platform.getTabIdentityGate;
      platform.identityChecks += 1;
      const tab = tabs.get(tabId);
      return tab ? ensureTab(tabId) : null;
    },
    getActiveTab: async () => {
      const id = platform.activeTabId;
      return id === null ? null : ensureTab(id);
    },
    listTabs: async () => [...tabs.values()],
    createTab: async (url) => {
      createdUrls.push(url);
      let nextId = 100;
      while (tabs.has(String(nextId))) nextId += 1;
      const tabId = String(nextId);
      const origin = url.startsWith("http") ? new URL(url).origin : "";
      const tab: LiveTabIdentity = {
        tab_id: tabId,
        frame_id: "0",
        document_id: `doc-create-${tabId}`,
        origin,
        url,
        title: "New tab",
        document_token: `doc-token-create-${tabId}`,
      };
      tabs.set(tabId, tab);
      if (platform.createTabGate !== null) await platform.createTabGate;
      return tab;
    },
    closeTab: async (tabId) => {
      closedTabIds.push(tabId);
      tabs.delete(tabId);
      grouped.delete(tabId);
      managedTabIds.delete(tabId);
    },
    ensureAkortTabGroup: async (tabId) => {
      ensureTab(tabId);
      grouped.add(tabId);
      managedTabIds.add(tabId);
      return { groupId: "group-akort", nativeGroupSupported: true };
    },
    isTabInAkortGroup: async (tabId) => {
      if (platform.isTabInAkortGroupGate !== null) await platform.isTabInAkortGroupGate;
      platform.attachmentChecks += 1;
      return grouped.has(tabId);
    },
    navigateTab: async (tabId, url, signal) => {
      if (signal.aborted) throw new ProtocolError("stopped", "Call aborted", undefined);
      navigateUrls.push({ tabId, url });
      const current = ensureTab(tabId);
      const next: LiveTabIdentity = {
        ...current,
        document_id: `${current.document_id}-nav`,
        document_token: `doc-token-${tabId}-${current.document_id}-nav`,
        origin: new URL(url).origin,
        url,
      };
      tabs.set(tabId, next);
      if (options.emitTabChangedOnNavigate === true) {
        await Promise.resolve();
        platform.emitTabChanged(next);
      }
      options.onNavigateLanded?.(next, platform);
      return next;
    },
    resizeWindow: async (tabId, width, height, signal) => {
      if (options.abortableCalls === true) await abortableTestCall(signal);
      if (signal?.aborted) throw new ProtocolError("stopped", "Call aborted", undefined);
      ensureTab(tabId);
      return { width, height };
    },
    captureScreenshot: async (_tabId, _options, signal): Promise<Screenshot> => {
      if (options.abortableCalls === true) await abortableTestCall(signal);
      if (signal?.aborted) throw new ProtocolError("stopped", "Call aborted", undefined);
      return {
        mime_type: "image/png",
        data_base64: "aGVsbG8=",
        width: 100,
        height: 80,
      };
    },
    setManagedTabs: (tabIds) => {
      managedTabIds.clear();
      for (const id of tabIds) managedTabIds.add(id);
    },
    abortDocumentScripts: async (tabId, documentId, bindingId) => {
      documentScriptAborts.push({ tabId, documentId, bindingId });
    },
    sendContentMessage: async <T>(tabId: string, frameId: string, message: unknown, signal: AbortSignal): Promise<T> => {
      contentRequests.push({ tabId, frameId, message, signal });
      const request = message as ContentToolRequest;
      if (request.type === "TOOL_ABORT") {
        contentAborts.push(request.call_id);
        return null as T;
      }
      if (request.type === "STOP_BANNER_SHOW") {
        if (options.mountBanner === false) throw new Error("Could not establish connection. Receiving end does not exist.");
        const token = documentTokenFor(tabId);
        return {
          type: "STOP_BANNER_ACK",
          binding_id: request.binding.binding_id,
          document_token: token,
          origin: request.binding.origin,
        } as T;
      }
      if (request.type === "STOP_BANNER_HIDE") return null as T;
      if (request.type !== "TOOL_EXEC") return null as T;
      const base = ensureTab(tabId);
      const token = documentTokenFor(tabId);
      if (request.tool === "read_page") {
        return {
          type: "TOOL_RESULT",
          call_id: request.call_id,
          result: {
            title: base.title ?? "Example",
            url: base.url,
            origin: base.origin,
            elements: [{ tag: "button", role: "button", name: "Continue", selector: "#continue" }],
          },
          document_id: request.binding.document_id,
          document_token: token,
          origin: request.binding.origin,
        } as T;
      }
      if (request.tool === "computer" && request.arguments.action === "wait") {
        return await new Promise<T>((_resolve, reject) => {
          const onAbort = () => reject(new ProtocolError("stopped", "Call aborted", request.binding));
          if (signal.aborted) {
            onAbort();
            return;
          }
          signal.addEventListener("abort", onAbort, { once: true });
        });
      }
      return {
        type: "TOOL_ERROR",
        call_id: request.call_id,
        code: "tool_unavailable",
        message: `unexpected content tool ${request.tool}`,
        document_id: request.binding.document_id,
        document_token: token,
        origin: request.binding.origin,
      } as T;
    },
    executePageScript: async () => ({ value: 42 }),
    getConsoleMessages: async (): Promise<ConsoleEntry[]> => [
      {
        level: "log",
        text: "hello",
        timestamp_ms: 1000,
        document_id: "doc-1",
        origin: "https://example.com",
      },
    ],
    getNetworkRequests: async () => networkEntries,
    onTabChanged: (cb) => {
      tabChangedListeners.add(cb);
      return () => {
        tabChangedListeners.delete(cb);
      };
    },
    onTabClosed: () => () => undefined,
    onStopRequested: (cb) => {
      stopListeners.add(cb);
      return () => {
        stopListeners.delete(cb);
      };
    },
    emitTabChanged(tab) {
      for (const listener of [...tabChangedListeners]) listener(tab);
    },
    emitStopRequested(tabId) {
      for (const listener of [...stopListeners]) listener(tabId);
    },
  };
  return platform;
}

function abortableTestCall(signal: AbortSignal | undefined): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    if (signal?.aborted) {
      reject(new ProtocolError("stopped", "Call aborted", undefined));
      return;
    }
    const onAbort = () => {
      clearTimeout(timer);
      reject(new ProtocolError("stopped", "Call aborted", undefined));
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, 2_000);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

function deferred<T = void>(): { promise: Promise<T>; resolve: (value: T) => void } {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

async function waitUntil(predicate: () => boolean, timeoutMs = 5_000): Promise<void> {
  const start = Date.now();
  while (!predicate()) {
    if (Date.now() - start > timeoutMs) throw new Error("timed out waiting for condition");
    await new Promise<void>((resolve) => setTimeout(resolve, 5));
  }
}

async function waitFor(predicate: () => Promise<boolean>, timeoutMs = 5_000, what = "condition"): Promise<void> {
  const start = Date.now();
  while (!(await predicate())) {
    if (Date.now() - start > timeoutMs) throw new Error(`timed out waiting for ${what}`);
    await new Promise<void>((resolve) => setTimeout(resolve, 5));
  }
}

async function waitForHello(port: StdioNativePort): Promise<void> {
  const start = Date.now();
  let snapshot = await port.control({ action: "snapshot" });
  while (snapshot.snapshot?.hello_received !== true) {
    if (Date.now() - start > 10_000) throw new Error("hello handshake was not received by the fake host");
    await new Promise<void>((resolve) => setTimeout(resolve, 5));
    snapshot = await port.control({ action: "snapshot" });
  }
}

async function waitForTranscript(
  port: StdioNativePort,
  predicate: (entry: Record<string, unknown>) => boolean,
): Promise<Record<string, unknown>> {
  const event = await port.waitForControlEvent(
    (candidate) => candidate.event === "transcript" && predicate(candidate.entry),
  );
  if (event.event !== "transcript") throw new Error("unexpected control event");
  return event.entry;
}

interface HostReply {
  response_type: string;
  outcome: string | null;
  code: string | null;
  response: Record<string, unknown>;
}

async function invokeHost(
  port: StdioNativePort,
  invoke: { tool: string; arguments: Record<string, unknown>; call_id: string; binding: BindingIdentity },
  timeoutMs = 8_000,
): Promise<HostReply> {
  const started = await port.control({ action: "invoke", ...invoke });
  if (started.ok !== true) throw new Error(`fake host rejected invoke: ${JSON.stringify(started)}`);
  const event = await port.waitForControlEvent(
    (candidate) => candidate.event === "host_invoke_reply" && candidate.call_id === invoke.call_id,
    timeoutMs,
  );
  if (event.event !== "host_invoke_reply") throw new Error("unexpected control event");
  return {
    response_type: event.response_type,
    outcome: event.outcome,
    code: event.code,
    response: event.response,
  };
}

async function popupStatus(runtime: ReturnType<typeof createExtensionRuntime>) {
  const status = await runtime.handlePopupMessage({ type: "POPUP_GET_STATUS" });
  if (!("connected" in status)) throw new Error(`unexpected status response ${JSON.stringify(status)}`);
  return status;
}

async function startRuntimeWithTab(options: TestPlatformOptions = {}) {
  const ports: StdioNativePort[] = [];
  const platform = createTestPlatform(
    () => {
      const port = new StdioNativePort();
      ports.push(port);
      return port;
    },
    options,
  );
  platform.tabs.set("12", {
    tab_id: "12",
    frame_id: "0",
    document_id: "doc-6",
    origin: "https://example.com",
    url: "https://example.com/page",
    title: "Example",
    document_token: "doc-token-12",
  });
  platform.activeTabId = options.activeTabId ?? "12";
  const runtime = createExtensionRuntime(platform);
  runtime.start();
  await waitUntil(() => ports.length === 1);
  const port = ports[0];
  if (!port) throw new Error("runtime did not connect to the fake host");
  await waitForHello(port);
  return { runtime, platform, port, ports };
}

const BOOTSTRAP_BINDING: BindingIdentity = {
  binding_id: "bootstrap-unused",
  actor_id: "actor-bootstrap",
  mission_id: "mission-bootstrap",
  profile_id: "profile-1",
  tab_id: "0",
  frame_id: "0",
  document_id: "doc-bootstrap",
  origin: "https://example.com",
  attachment: "akort_tab_group",
};

interface BootstrappedTab {
  tab: LiveTabIdentity;
  binding: BindingIdentity;
}

// Drives the host-issued blank tabs_create bootstrap, then binds the Akort-grouped tab.
async function bootstrapTab(
  runtime: ReturnType<typeof createExtensionRuntime>,
  platform: TestPlatform,
  port: StdioNativePort,
  url: string,
  callId: string,
): Promise<BootstrappedTab> {
  const blank = url === "" || url === "about:blank";
  const reply = await invokeHost(port, {
    tool: "tabs_create",
    arguments: { url: "about:blank" },
    call_id: callId,
    binding: BOOTSTRAP_BINDING,
  });
  if (reply.response_type !== "result") {
    throw new Error(`tabs_create bootstrap failed: ${JSON.stringify(reply)}`);
  }
  const result = reply.response.result as Record<string, unknown>;
  const tabId = String(result.tab_id);
  const created = platform.tabs.get(tabId);
  if (!created) throw new Error(`bootstrap tab ${tabId} was not created`);
  const tab: LiveTabIdentity = blank
    ? { ...created, url: "about:blank", origin: "" }
    : { ...created, url, origin: new URL(url).origin };
  platform.tabs.set(tabId, tab);
  const binding = await runtime.bindTab({
    actor_id: BOOTSTRAP_BINDING.actor_id,
    mission_id: BOOTSTRAP_BINDING.mission_id,
    profile_id: platform.profileId,
    tab_id: tab.tab_id,
    frame_id: tab.frame_id,
    document_id: tab.document_id,
    origin: tab.origin,
    attachment: "akort_tab_group",
  });
  return { tab, binding };
}

function msgType(entry: { message: unknown }): string {
  return (entry.message as { type?: string }).type ?? "";
}

describe("Suite B: ExtensionCoreRuntime wired to the real stdio fake host", () => {
  it("attaches the active tab from the popup, mounts the Stop banner and accepts host-issued invokes", async () => {
    const ports: StdioNativePort[] = [];
    const platform = createTestPlatform(
      () => {
        const port = new StdioNativePort();
        ports.push(port);
        return port;
      },
      { activeTabId: "12" },
    );
    platform.tabs.set("12", {
      tab_id: "12",
      frame_id: "0",
      document_id: "doc-1",
      origin: "https://example.com",
      url: "https://example.com/page",
      title: "Example",
      document_token: "doc-token-12",
    });
    const runtime = createExtensionRuntime(platform);
    try {
      runtime.start();
      await waitUntil(() => ports.length === 1);
      const port = ports[0];
      if (!port) throw new Error("runtime did not connect");
      await waitForHello(port);

      const status = await popupStatus(runtime);
      expect(status).toMatchObject({ connected: true, daemon_connected: true, browser: "chrome", host_name: "dev.akort.browser_host" });
      expect(status.active_tab).toMatchObject({ tab_id: "12", origin: "https://example.com" });
      expect(status.bindings).toEqual([]);

      const attached = await runtime.handlePopupMessage({ type: "POPUP_ATTACH_ACTIVE_TAB" });
      expect(attached).toMatchObject({ ok: true, tab_id: "12", bound: true });
      if (!("binding_id" in attached) || attached.binding_id === undefined) {
        throw new Error(`attach did not return a binding_id: ${JSON.stringify(attached)}`);
      }
      expect(attached.binding_id).toBe("bind-1");

      const afterAttach = await popupStatus(runtime);
      expect(afterAttach.bindings).toHaveLength(1);
      const bound = afterAttach.bindings[0] as BindingIdentity;
      expect(bound).toMatchObject({ binding_id: "bind-1", tab_id: "12", attachment: "user_attached" });
      await waitUntil(() => platform.contentRequests.some((entry) => msgType(entry) === "STOP_BANNER_SHOW"));
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.bindings).toMatchObject([
        { state: "active", binding: { binding_id: "bind-1", attachment: "user_attached" } },
      ]);

      const reply = await invokeHost(port, {
        tool: "read_page",
        arguments: {},
        call_id: "popup-call-1",
        binding: bound,
      });
      expect(reply.response_type).toBe("result");
      expect(reply.outcome).toBe("ok");
      expect(reply.response).toMatchObject({ call_id: "popup-call-1", type: "result", outcome: "ok", binding: bound });
      expect((reply.response.result as { title?: string }).title).toBe("Example");
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("unbound bootstrap tabs_create fails closed on a claimed approval and only opens about:blank in the Akort group (#3)", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      const claimed = await invokeHost(port, {
        tool: "tabs_create",
        arguments: { url: "https://example.com/unverified" },
        call_id: "bootstrap-claimed-1",
        binding: { ...BOOTSTRAP_BINDING, external_origin_approval: "approved" },
      });
      expect(claimed.response_type).toBe("error");
      expect(claimed.code).toBe("approval_denied");
      expect(platform.createdUrls).toEqual([]);
      expect(platform.navigateUrls).toEqual([]);

      const blank = await invokeHost(port, {
        tool: "tabs_create",
        arguments: { url: "about:blank" },
        call_id: "bootstrap-blank-1",
        binding: { ...BOOTSTRAP_BINDING, external_origin_approval: "approved" },
      });
      expect(blank.response_type).toBe("result");
      expect(blank.outcome).toBe("ok");
      const result = blank.response.result as Record<string, unknown>;
      expect(result.url).toBe("about:blank");
      expect(platform.createdUrls).toEqual(["about:blank"]);
      expect(platform.grouped.has(String(result.tab_id))).toBe(true);
      expect(platform.navigateUrls).toEqual([]);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("bound tabs_create binds the destination in the Akort group and the returned binding serves invokes (F372)", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/start", "bound-create-bootstrap");
      const created = await invokeHost(port, {
        tool: "tabs_create",
        arguments: { url: "https://example.com/next" },
        call_id: "bound-create-1",
        binding: boot.binding,
      });
      expect(created.response_type).toBe("result");
      expect(created.outcome).toBe("ok");
      const result = created.response.result as Record<string, unknown>;
      const newTabId = String(result.tab_id);
      expect(result).toMatchObject({ url: "https://example.com/next", origin: "https://example.com", group_id: "group-akort" });
      expect(result.binding_id).toBeTruthy();
      const binding = result.binding as BindingIdentity;
      expect(binding).toMatchObject({
        tab_id: newTabId,
        origin: "https://example.com",
        attachment: "akort_tab_group",
        actor_id: boot.binding.actor_id,
        mission_id: boot.binding.mission_id,
      });
      expect(platform.grouped.has(newTabId)).toBe(true);
      expect(platform.navigateUrls).toEqual([{ tabId: newTabId, url: "https://example.com/next" }]);
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.bindings.some((entry) => entry.binding.binding_id === binding.binding_id)).toBe(true);

      const followUp = await invokeHost(port, {
        tool: "read_page",
        arguments: {},
        call_id: "bound-create-2",
        binding,
      });
      expect(followUp.response_type).toBe("result");
      expect(followUp.outcome).toBe("ok");
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("waits for CONTENT_READY before binding a Firefox legacy (no native documentId) created tab (F508)", async () => {
    let createdTabId: string | undefined;
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    let legacyReads = 0;
    const originalGetTabIdentity = platform.getTabIdentity.bind(platform);
    platform.getTabIdentity = async (tabId, frameId) => {
      const tab = platform.tabs.get(tabId);
      if (tab?.native_document_id === false) {
        legacyReads += 1;
        return { ...tab };
      }
      return originalGetTabIdentity(tabId, frameId);
    };
    platform.navigateTab = async (tabId, url, signal) => {
      if (signal.aborted) throw new ProtocolError("stopped", "Call aborted", undefined);
      platform.navigateUrls.push({ tabId, url });
      createdTabId = tabId;
      const landed: LiveTabIdentity = {
        tab_id: tabId,
        frame_id: "0",
        document_id: "doc-ff-legacy",
        origin: new URL(url).origin,
        url,
        title: "Firefox legacy",
        native_document_id: false,
      };
      platform.tabs.set(tabId, landed);
      return { ...landed };
    };
    try {
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/start", "ff-legacy-bootstrap");
      const bindCountBefore = (await port.control({ action: "snapshot" })).snapshot?.transcript.filter(
        (entry) => entry.type === "bind",
      ).length;
      const started = await port.control({
        action: "invoke",
        tool: "tabs_create",
        arguments: { url: "https://example.com/ff-legacy" },
        call_id: "ff-legacy-create-1",
        binding: boot.binding,
      });
      expect(started.ok).toBe(true);
      await waitUntil(() => createdTabId !== undefined);
      const newTabId = createdTabId as string;
      await waitUntil(() => legacyReads >= 2);
      expect(platform.tabs.get(newTabId)?.document_token).toBeUndefined();
      expect(platform.closedTabIds).not.toContain(newTabId);
      const pending = await port.control({ action: "snapshot" });
      expect(pending.snapshot?.transcript.filter((entry) => entry.type === "bind").length).toBe(bindCountBefore);

      const tokenless = platform.tabs.get(newTabId)!;
      platform.tabs.set(newTabId, { ...tokenless, document_token: "ff-late-tok" });
      runtime.handleContentReady(newTabId, "0", "ff-late-tok");
      const event = await port.waitForControlEvent(
        (candidate) => candidate.event === "host_invoke_reply" && candidate.call_id === "ff-legacy-create-1",
      );
      if (event.event !== "host_invoke_reply") throw new Error("unexpected control event");
      expect(event.response_type).toBe("result");
      expect(event.outcome).toBe("ok");
      const result = event.response.result as Record<string, unknown>;
      expect(String(result.tab_id)).toBe(newTabId);
      expect(result.binding_id).toBeTruthy();
      const binding = result.binding as BindingIdentity;
      expect(binding).toMatchObject({
        tab_id: newTabId,
        document_id: "doc-ff-legacy",
        origin: "https://example.com",
        attachment: "akort_tab_group",
      });
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.bindings.some((entry) => entry.binding.binding_id === binding.binding_id)).toBe(true);
      const followUp = await invokeHost(port, {
        tool: "read_page",
        arguments: {},
        call_id: "ff-legacy-read-1",
        binding,
      });
      expect(followUp.response_type).toBe("result");
      expect(followUp.outcome).toBe("ok");
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("aborts a waiting Firefox legacy tabs_create on stopAll with stopped and closes the created tab (F508)", async () => {
    let createdTabId: string | undefined;
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    let legacyReads = 0;
    const originalGetTabIdentity = platform.getTabIdentity.bind(platform);
    platform.getTabIdentity = async (tabId, frameId) => {
      const tab = platform.tabs.get(tabId);
      if (tab?.native_document_id === false) {
        legacyReads += 1;
        return { ...tab };
      }
      return originalGetTabIdentity(tabId, frameId);
    };
    platform.navigateTab = async (tabId, url, signal) => {
      if (signal.aborted) throw new ProtocolError("stopped", "Call aborted", undefined);
      platform.navigateUrls.push({ tabId, url });
      createdTabId = tabId;
      const landed: LiveTabIdentity = {
        tab_id: tabId,
        frame_id: "0",
        document_id: "doc-ff-legacy-stop",
        origin: new URL(url).origin,
        url,
        title: "Firefox legacy stop",
        native_document_id: false,
      };
      platform.tabs.set(tabId, landed);
      return { ...landed };
    };
    try {
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/start", "ff-legacy-stop-bootstrap");
      const started = await port.control({
        action: "invoke",
        tool: "tabs_create",
        arguments: { url: "https://example.com/ff-legacy-stop" },
        call_id: "ff-legacy-stop-1",
        binding: boot.binding,
      });
      expect(started.ok).toBe(true);
      await waitUntil(() => createdTabId !== undefined && legacyReads >= 2);
      const newTabId = createdTabId as string;
      expect(platform.tabs.get(newTabId)?.document_token).toBeUndefined();
      runtime.stopAll();
      const event = await port.waitForControlEvent(
        (candidate) => candidate.event === "host_invoke_reply" && candidate.call_id === "ff-legacy-stop-1",
      );
      if (event.event !== "host_invoke_reply") throw new Error("unexpected control event");
      expect(event.response_type).toBe("error");
      expect(event.code).toBe("stopped");
      await waitUntil(() => platform.closedTabIds.includes(newTabId));
      expect(platform.tabs.has(newTabId)).toBe(false);
      expect((await popupStatus(runtime)).bindings).toEqual([]);
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.bindings.some((entry) => entry.binding.tab_id === newTabId)).toBe(false);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("rejects binding a non-native-documentId tab with no document_token at bindTab with identity_mismatch (#6/F373)", async () => {
    const ports: StdioNativePort[] = [];
    const platform = createTestPlatform(() => {
      const port = new StdioNativePort();
      ports.push(port);
      return port;
    });
    const syntheticTab: LiveTabIdentity = {
      tab_id: "31",
      frame_id: "0",
      document_id: "doc-synthetic-31",
      origin: "https://example.com",
      url: "https://example.com/page",
      title: "Synthetic",
      native_document_id: false,
    };
    platform.tabs.set("31", syntheticTab);
    platform.activeTabId = "31";
    // Model a browser whose adapter reports no content-ready document_token yet.
    const tokenlessIdentity = async (tabId: string): Promise<LiveTabIdentity | null> =>
      tabId === "31" ? { ...syntheticTab } : null;
    platform.getTabIdentity = tokenlessIdentity;
    platform.getActiveTab = async () => ({ ...syntheticTab });
    const runtime = createExtensionRuntime(platform);
    try {
      runtime.start();
      await waitUntil(() => ports.length === 1);
      const port = ports[0]!;
      await waitForHello(port);
      const attached = await runtime.handlePopupMessage({ type: "POPUP_ATTACH_ACTIVE_TAB" });
      expect(attached).toMatchObject({ ok: true, tab_id: "31", bound: false });
      expect((attached as { error?: string }).error).toContain("Document identity not yet established");
      await expect(
        runtime.bindTab({
          actor_id: "actor-direct",
          mission_id: "mission-direct",
          profile_id: platform.profileId,
          tab_id: "31",
          frame_id: "0",
          document_id: "doc-synthetic-31",
          origin: "https://example.com",
          attachment: "user_attached",
        }),
      ).rejects.toMatchObject({ name: "ProtocolError", code: "identity_mismatch" });
      expect((await popupStatus(runtime)).bindings).toEqual([]);
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.transcript.some((entry) => entry.type === "bind")).toBe(false);
      expect(platform.contentRequests.some((entry) => msgType(entry) === "STOP_BANNER_SHOW")).toBe(false);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("retries installConsoleHook on the next page tool after an install failure", async () => {
    const ports: StdioNativePort[] = [];
    const platform = createTestPlatform(() => {
      const port = new StdioNativePort();
      ports.push(port);
      return port;
    });
    let installCalls = 0;
    platform.tabs.set("12", {
      tab_id: "12",
      frame_id: "0",
      document_id: "doc-6",
      origin: "https://example.com",
      url: "https://example.com/page",
      title: "Example",
      document_token: "doc-token-12",
      native_document_id: true,
    });
    (platform as TestPlatform & { installConsoleHook?: unknown }).installConsoleHook = async () => {
      installCalls += 1;
      if (installCalls === 1) throw new Error("first install failed");
    };
    platform.activeTabId = "12";
    const runtime = createExtensionRuntime(platform);
    try {
      runtime.start();
      await waitUntil(() => ports.length === 1);
      const port = ports[0]!;
      await waitForHello(port);
      const attached = await runtime.handlePopupMessage({ type: "POPUP_ATTACH_ACTIVE_TAB" });
      expect(attached).toMatchObject({ ok: true, tab_id: "12", bound: true });
      const binding = (await popupStatus(runtime)).bindings[0] as BindingIdentity;

      const first = await invokeHost(port, { tool: "read_page", arguments: {}, call_id: "console-retry-1", binding });
      expect(first.response_type).toBe("result");
      expect(first.outcome).toBe("ok");
      const third = await invokeHost(port, { tool: "read_page", arguments: {}, call_id: "console-retry-2", binding });
      expect(third.response_type).toBe("result");
      expect(third.outcome).toBe("ok");
      expect(installCalls).toBeGreaterThanOrEqual(2);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("bootstraps a host-issued tabs_create in the Akort group: unbound opens about:blank and a bound grant binds the destination", async () => {
    const ports: StdioNativePort[] = [];
    const platform = createTestPlatform(() => {
      const port = new StdioNativePort();
      ports.push(port);
      return port;
    });
    const runtime = createExtensionRuntime(platform);
    try {
      runtime.start();
      await waitUntil(() => ports.length === 1);
      const port = ports[0];
      if (!port) throw new Error("runtime did not connect");
      await waitForHello(port);
      expect(platform.grouped.size).toBe(0);

      const unbound = await invokeHost(port, {
        tool: "tabs_create",
        arguments: {},
        call_id: "bootstrap-call-1",
        binding: BOOTSTRAP_BINDING,
      });
      expect(unbound.response_type).toBe("result");
      expect(unbound.outcome).toBe("ok");
      const blankResult = unbound.response.result as Record<string, unknown>;
      const blankTabId = String(blankResult.tab_id);
      expect(blankResult).toMatchObject({ url: "about:blank", group_id: "group-akort" });
      expect(platform.createdUrls).toEqual(["about:blank"]);
      expect(platform.grouped.has(blankTabId)).toBe(true);
      expect(platform.navigateUrls).toEqual([]);
      expect((await popupStatus(runtime)).bindings).toEqual([]);

      // The host binds the grouped tab to a real origin, then creates a destination via that bound grant.
      const live: LiveTabIdentity = {
        ...(platform.tabs.get(blankTabId) as LiveTabIdentity),
        url: "https://example.com/start",
        origin: "https://example.com",
        document_token: "doc-token-bound-start",
      };
      platform.tabs.set(blankTabId, live);
      const parentBinding = await runtime.bindTab({
        actor_id: BOOTSTRAP_BINDING.actor_id,
        mission_id: BOOTSTRAP_BINDING.mission_id,
        profile_id: platform.profileId,
        tab_id: live.tab_id,
        frame_id: live.frame_id,
        document_id: live.document_id,
        origin: live.origin,
        attachment: "akort_tab_group",
      });
      const reply = await invokeHost(port, {
        tool: "tabs_create",
        arguments: { url: "https://example.com/new" },
        call_id: "bootstrap-call-2",
        binding: parentBinding,
      });
      expect(reply.response_type).toBe("result");
      expect(reply.outcome).toBe("ok");
      const result = reply.response.result as Record<string, unknown>;
      expect(result.binding_id).toBe("bind-2");
      expect(result).toMatchObject({ origin: "https://example.com", url: "https://example.com/new", group_id: "group-akort" });
      const tabId = String(result.tab_id);
      expect(platform.createdUrls).toEqual(["about:blank", "about:blank"]);
      expect(platform.navigateUrls).toEqual([{ tabId, url: "https://example.com/new" }]);
      expect(platform.grouped.has(tabId)).toBe(true);
      expect(platform.managedTabIds.has(tabId)).toBe(true);
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.bindings).toMatchObject([
        { state: "active", binding: { binding_id: "bind-1", attachment: "akort_tab_group" } },
        {
          state: "active",
          binding: {
            binding_id: "bind-2",
            actor_id: "actor-bootstrap",
            mission_id: "mission-bootstrap",
            attachment: "akort_tab_group",
            origin: "https://example.com",
          },
        },
      ]);
      const binding = result.binding as BindingIdentity;
      const followUp = await invokeHost(port, {
        tool: "read_page",
        arguments: {},
        call_id: "bootstrap-call-3",
        binding,
      });
      expect(followUp.outcome).toBe("ok");
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("revokes a pending bind when Stop arrives in flight without installing the grant", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      // Group a fresh tab via tabs_create without navigating so no binding is installed yet.
      const created = await invokeHost(port, {
        tool: "tabs_create",
        arguments: {},
        call_id: "pending-create-1",
        binding: BOOTSTRAP_BINDING,
      });
      expect(created.response_type).toBe("result");
      const tabId = String((created.response.result as Record<string, unknown>).tab_id);
      expect(platform.grouped.has(tabId)).toBe(true);
      expect((await popupStatus(runtime)).bindings).toEqual([]);
      const live: LiveTabIdentity = {
        tab_id: tabId,
        frame_id: "0",
        document_id: "doc-pending-1",
        origin: "https://example.com",
        url: "https://example.com/pending",
        document_token: "doc-token-pending",
      };
      platform.tabs.set(tabId, live);

      expect((await port.control({ action: "hold_next_bind" })).ok).toBe(true);
      const pending = runtime
        .bindTab({
          actor_id: "actor-pending",
          mission_id: "mission-pending",
          profile_id: "profile-1",
          tab_id: tabId,
          frame_id: "0",
          document_id: "doc-pending-1",
          origin: "https://example.com",
          attachment: "akort_tab_group",
        })
        .then(
          () => null,
          (error: unknown) => error,
        );
      await waitFor(async () => (await port.control({ action: "snapshot" })).snapshot?.held_bind != null, 2_000, "held bind");

      runtime.stopTab(tabId);
      expect((await port.control({ action: "release_bind" })).ok).toBe(true);
      const pendingError = await pending;
      expect(pendingError).toMatchObject({ code: "stopped" });

      const stop = await waitForTranscript(port, (entry) => entry.type === "stop" && entry.binding_id === "bind-1");
      expect(stop).toMatchObject({ type: "stop", binding_id: "bind-1" });
      await waitForTranscript(port, (entry) => entry.type === "event" && entry.event === "stopped" && entry.binding_id === "bind-1");
      const unbind = await waitForTranscript(port, (entry) => entry.type === "unbind" && entry.binding_id === "bind-1");
      expect(unbind).toMatchObject({ type: "unbind", binding_id: "bind-1" });

      expect((await popupStatus(runtime)).bindings).toEqual([]);
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.bindings.some((entry) => entry.binding.binding_id === "bind-1")).toBe(false);
      expect(snapshot.snapshot?.transcript.some((entry) => entry.type === "bind_replied")).toBe(false);
      expect(platform.contentRequests.some((entry) => msgType(entry) === "STOP_BANNER_SHOW")).toBe(false);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("completes navigate while a live onTabChanged fires mid-navigation and invalidates the old binding", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab({ emitTabChangedOnNavigate: true });
    try {
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/start", "nav-bootstrap-1");
      const bound = boot.binding;
      const tabId = boot.tab.tab_id;

      const navigateReply = await invokeHost(port, {
        tool: "navigate",
        arguments: { url: "https://example.com/next" },
        call_id: "nav-call-1",
        binding: bound,
      });
      expect(navigateReply.response_type).toBe("result");
      expect(navigateReply.outcome).toBe("ok");
      expect(navigateReply.response.result).toMatchObject({ url: "https://example.com/next", origin: "https://example.com" });
      await waitForTranscript(
        port,
        (entry) => entry.type === "event" && entry.event === "tab_changed" && entry.binding_id === bound.binding_id,
      );
      expect((await popupStatus(runtime)).bindings).toEqual([]);

      const stale = await invokeHost(port, {
        tool: "read_page",
        arguments: {},
        call_id: "nav-call-2",
        binding: bound,
      });
      expect(stale.response_type).toBe("error");
      expect(stale.code).toBe("identity_mismatch");
      expect(platform.tabs.get(tabId)?.url).toBe("https://example.com/next");
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("revokes all active grants when the native host disconnects so reconnect cannot reuse stale grants", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/grant", "disc-bootstrap-1");
      expect((await popupStatus(runtime)).bindings.map((binding) => binding.binding_id)).toEqual([boot.binding.binding_id]);

      port.disconnect();
      await waitFor(async () => {
        const status = await popupStatus(runtime);
        return !status.connected && status.bindings.length === 0;
      }, 3_000, "disconnect revocation");

      expect(await runtime.handlePopupMessage({ type: "POPUP_RECONNECT" })).toMatchObject({ ok: true });
      await waitUntil(() => ports.length === 2);
      const reconnectedPort = ports[1];
      if (!reconnectedPort) throw new Error("runtime did not reconnect");
      await waitForHello(reconnectedPort);
      const afterReconnect = await popupStatus(runtime);
      expect(afterReconnect.connected).toBe(true);
      expect(afterReconnect.bindings).toEqual([]);
      expect(platform.grouped.has(boot.tab.tab_id)).toBe(true);

      const staleInvoke = await invokeHost(reconnectedPort, {
        tool: "read_page",
        arguments: {},
        call_id: "disc-call-1",
        binding: boot.binding,
      });
      expect(staleInvoke.response_type).toBe("error");
      expect(["stopped", "not_bound"]).toContain(staleInvoke.code);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("revokes an in-tab Stop immediately and rejects a still-registered stopped binding with stopped", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/stop", "stop-bootstrap-1");
      const binding = boot.binding;
      await waitUntil(() => platform.contentRequests.some((entry) => msgType(entry) === "STOP_BANNER_SHOW"));

      platform.emitStopRequested(boot.tab.tab_id);
      const stopReply = await invokeHost(port, {
        tool: "computer",
        arguments: { action: "wait", ms: 1_000 },
        call_id: "stop-race-1",
        binding,
      });
      // The revoked binding no longer exists after unbind, so the host reports not_bound.
      expect(stopReply.response_type).toBe("error");
      expect(["stopped", "not_bound"]).toContain(stopReply.code);
      await waitForTranscript(port, (entry) => entry.type === "stop" && entry.binding_id === binding.binding_id);
      await waitForTranscript(port, (entry) => entry.type === "event" && entry.event === "stopped" && entry.binding_id === binding.binding_id);
      await waitForTranscript(port, (entry) => entry.type === "unbind" && entry.binding_id === binding.binding_id);
      expect((await popupStatus(runtime)).bindings).toEqual([]);
      expect(platform.contentAborts.length === 0 || platform.contentAborts.includes("stop-race-1")).toBe(true);

      // Host-issued stop keeps the binding registered and stopped so later calls still report stopped.
      const second = await bootstrapTab(runtime, platform, port, "https://example.com/stop2", "stop-bootstrap-2");
      expect((await port.control({ action: "host_stop", binding_id: second.binding.binding_id })).ok).toBe(true);
      await waitUntil(() => platform.contentRequests.some((entry) => msgType(entry) === "STOP_BANNER_HIDE"));
      const stillStopped = await invokeHost(port, {
        tool: "read_page",
        arguments: {},
        call_id: "stop-call-2",
        binding: second.binding,
      });
      expect(stillStopped.response_type).toBe("error");
      expect(stillStopped.code).toBe("stopped");
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("redacts Authorization Bearer, cookies and query secrets from read_network_requests", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      platform.networkEntries.push({
        request_id: "req-redact",
        method: "POST",
        url: "https://example.com/api?page=2&token=abc123&session=raw-session&plain=keep",
        status: 201,
        request_headers: {
          Accept: "application/json",
          Authorization: "Bearer super-secret",
          Cookie: "session=abc",
          "X-Api-Key": "raw-key",
          "Content-Type": "application/json",
        },
        response_headers: { "Set-Cookie": "sid=xyz", "X-Request-Id": "req-1" },
        timestamp_ms: 1000,
        document_id: "doc-6",
        origin: "https://example.com",
      });
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/net", "net-bootstrap-1");
      // Network entries are scoped to the binding document; point the entry at the bootstrapped document.
      platform.networkEntries[0] = { ...platform.networkEntries[0]!, document_id: boot.tab.document_id };
      const reply = await invokeHost(port, {
        tool: "read_network_requests",
        arguments: {},
        call_id: "redact-call-1",
        binding: boot.binding,
      });
      expect(reply.outcome).toBe("ok");
      const requests = (reply.response.result as { requests: Array<Record<string, unknown>> }).requests;
      const entry = requests[0] as Record<string, unknown>;
      expect(entry.request_headers).toEqual({
        Accept: "application/json",
        Authorization: REDACTED_VALUE,
        Cookie: REDACTED_VALUE,
        "X-Api-Key": REDACTED_VALUE,
        "Content-Type": "application/json",
      });
      expect(entry.response_headers).toEqual({ "Set-Cookie": REDACTED_VALUE, "X-Request-Id": "req-1" });
      const url = String(entry.url);
      expect(url).toContain("token=%5BREDACTED%5D");
      expect(url).toContain("session=%5BREDACTED%5D");
      expect(url).toContain("plain=keep");
      expect(url).not.toContain("abc123");
      expect(url).not.toContain("raw-session");
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("denies an external origin with approval_denied until approval_updated approves it", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/approval", "approval-bootstrap-1");
      const bound = boot.binding;

      const denied = await invokeHost(port, {
        tool: "navigate",
        arguments: { url: "https://external.example/start" },
        call_id: "approval-call-1",
        binding: bound,
      });
      expect(denied.response_type).toBe("error");
      expect(denied.code).toBe("approval_denied");

      expect(
        (await port.control({ action: "host_event", event: "approval_updated", binding_id: bound.binding_id, detail: { external_origin_approval: "denied" } }))
          .ok,
      ).toBe(true);
      await waitForTranscript(port, (entry) => entry.type === "event" && entry.event === "approval_updated");
      const stillDenied = await invokeHost(port, {
        tool: "navigate",
        arguments: { url: "https://external.example/start" },
        call_id: "approval-call-2",
        binding: bound,
      });
      expect(stillDenied.response_type).toBe("error");
      expect(stillDenied.code).toBe("approval_denied");

      expect(
        (
          await port.control({
            action: "host_event",
            event: "approval_updated",
            binding_id: bound.binding_id,
            detail: { external_origin_approval: "approved", target_origin: "https://external.example" },
          })
        ).ok,
      ).toBe(true);
      await waitForTranscript(port, (entry) => entry.type === "event" && entry.event === "approval_updated");
      const allowed = await invokeHost(port, {
        tool: "navigate",
        arguments: { url: "https://external.example/start" },
        call_id: "approval-call-3",
        binding: bound,
      });
      expect(allowed.response_type).toBe("result");
      expect(allowed.outcome).toBe("ok");
      expect(allowed.response.result).toMatchObject({ url: "https://external.example/start", origin: "https://external.example" });
      expect(platform.navigateUrls.some((entry) => entry.url === "https://external.example/start")).toBe(true);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("extracts the assigned binding id from receipt.result.id replies (proto common Receipt.result Ref)", async () => {
    const ports: StdioNativePort[] = [];
    const platform = createTestPlatform(() => {
      const port = new StdioNativePort({ args: ["--bind-receipt-result-id"] });
      ports.push(port);
      return port;
    });
    const runtime = createExtensionRuntime(platform);
    try {
      runtime.start();
      await waitUntil(() => ports.length === 1);
      const port = ports[0];
      if (!port) throw new Error("runtime did not connect");
      await waitForHello(port);
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/receipt", "receipt-bootstrap-1");
      expect(boot.binding.binding_id).toBe("bind-1");
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.bind_mode).toBe("receipt_result_id");
      const transcript = await waitForTranscript(port, (entry) => entry.type === "bind" && entry.binding_id === "bind-1");
      expect(transcript).toMatchObject({ type: "bind", binding_id: "bind-1" });
      const reply = await invokeHost(port, {
        tool: "read_page",
        arguments: {},
        call_id: "receipt-call-1",
        binding: boot.binding,
      });
      expect(reply.outcome).toBe("ok");
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("runs hello, bind, host-invoked tools and approval-request end to end", async () => {
    const ports: StdioNativePort[] = [];
    const platform = createTestPlatform(() => {
      const port = new StdioNativePort();
      ports.push(port);
      return port;
    });
    const runtime = createExtensionRuntime(platform);
    try {
      runtime.start();
      await waitUntil(() => ports.length === 1);
      const port = ports[0];
      if (!port) throw new Error("runtime did not connect");
      await waitForHello(port);

      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/e2e", "e2e-bootstrap-1");
      expect(AKORT_TAB_GROUP_TITLE).toBe("Akort");
      expect(AKORT_TAB_GROUP_COLOR_HEX).toBe("#E5A93B");
      const readReply = await invokeHost(port, {
        tool: "read_page",
        arguments: {},
        call_id: "e2e-call-1",
        binding: boot.binding,
      });
      expect(readReply.outcome).toBe("ok");
      expect((readReply.response.result as { title?: string }).title).toBe("New tab");

      const approvalRequest = await invokeHost(
        port,
        {
          tool: "navigate",
          arguments: { url: "https://external.example/start" },
          call_id: "e2e-call-2",
          binding: boot.binding,
        },
      );
      expect(approvalRequest.response_type).toBe("error");
      expect(approvalRequest.code).toBe("approval_denied");
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("bootstrap tabs_create fails closed with approval_denied without approval while about:blank succeeds", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      const denied = await invokeHost(port, {
        tool: "tabs_create",
        arguments: { url: "https://example.com/unapproved" },
        call_id: "bootstrap-denied-1",
        binding: BOOTSTRAP_BINDING,
      });
      expect(denied.response_type).toBe("error");
      expect(denied.code).toBe("approval_denied");
      expect(platform.createdUrls).toEqual([]);
      expect(platform.navigateUrls).toEqual([]);

      const blank = await invokeHost(port, {
        tool: "tabs_create",
        arguments: {},
        call_id: "bootstrap-blank-1",
        binding: BOOTSTRAP_BINDING,
      });
      expect(blank.response_type).toBe("result");
      expect(blank.outcome).toBe("ok");
      const blankResult = blank.response.result as Record<string, unknown>;
      expect(blankResult.url).toBe("about:blank");
      expect(platform.createdUrls).toEqual(["about:blank"]);
      expect(platform.grouped.has(String(blankResult.tab_id))).toBe(true);
      expect(platform.navigateUrls).toEqual([]);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("revokes a pending bind when Stop fires during getAttachment before sendBind", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      const created = await invokeHost(port, {
        tool: "tabs_create",
        arguments: {},
        call_id: "pending-attach-create-1",
        binding: BOOTSTRAP_BINDING,
      });
      expect(created.response_type).toBe("result");
      const tabId = String((created.response.result as Record<string, unknown>).tab_id);
      platform.tabs.set(tabId, {
        tab_id: tabId,
        frame_id: "0",
        document_id: "doc-pending-attach",
        origin: "https://example.com",
        url: "https://example.com/pending-attach",
        document_token: "doc-token-pending-attach",
      });
      const gate = deferred();
      platform.isTabInAkortGroupGate = gate.promise;
      const pending = runtime
        .bindTab({
          actor_id: "actor-pending-attach",
          mission_id: "mission-pending-attach",
          profile_id: "profile-1",
          tab_id: tabId,
          frame_id: "0",
          document_id: "doc-pending-attach",
          origin: "https://example.com",
          attachment: "akort_tab_group",
        })
        .then(
          () => null,
          (error: unknown) => error,
        );
      await waitUntil(() => platform.isTabInAkortGroupGate !== null);
      await new Promise<void>((resolve) => setTimeout(resolve, 10));
      runtime.stopTab(tabId);
      gate.resolve();
      const pendingError = await pending;
      expect(pendingError).toMatchObject({ code: "stopped" });
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.transcript.some((entry) => entry.type === "bind")).toBe(false);
      expect(snapshot.snapshot?.bindings).toEqual([]);
      expect((await popupStatus(runtime)).bindings).toEqual([]);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("aborts an in-flight bootstrap tabs_create on stopAll, closes the created tab and blocks the ok reply", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      const gate = deferred();
      platform.createTabGate = gate.promise;
      const started = await port.control({
        action: "invoke",
        tool: "tabs_create",
        arguments: {},
        call_id: "stop-all-create-1",
        binding: BOOTSTRAP_BINDING,
      });
      expect(started.ok).toBe(true);
      await waitUntil(() => platform.createTabGate !== null);
      await new Promise<void>((resolve) => setTimeout(resolve, 10));
      runtime.stopAll();
      gate.resolve();
      const event = await port.waitForControlEvent(
        (candidate) => candidate.event === "host_invoke_reply" && candidate.call_id === "stop-all-create-1",
      );
      if (event.event !== "host_invoke_reply") throw new Error("unexpected control event");
      expect(event.response_type).toBe("error");
      expect(event.code).toBe("stopped");
      const status = await popupStatus(runtime);
      expect(status.bindings).toEqual([]);
      expect(platform.closedTabIds.length).toBeGreaterThanOrEqual(1);
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.transcript.some((entry) => entry.type === "bind")).toBe(false);
      expect(snapshot.snapshot?.bindings).toEqual([]);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("invalidates a binding on CONTENT_READY with a mismatched instance_token and emits tab_changed instead of resending STOP_BANNER_SHOW", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/ready", "ready-bootstrap-1");
      const binding = boot.binding;
      await waitUntil(() => platform.contentRequests.some((entry) => msgType(entry) === "STOP_BANNER_SHOW"));
      const showCountBefore = platform.contentRequests.filter((entry) => msgType(entry) === "STOP_BANNER_SHOW").length;
      runtime.handleContentReady(boot.tab.tab_id, "0", "doc-token-mismatched");
      await waitForTranscript(
        port,
        (entry) => entry.type === "event" && entry.event === "tab_changed" && entry.binding_id === binding.binding_id,
      );
      expect((await popupStatus(runtime)).bindings).toEqual([]);
      const showCountAfter = platform.contentRequests.filter((entry) => msgType(entry) === "STOP_BANNER_SHOW").length;
      expect(showCountAfter).toBe(showCountBefore);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("revokes the old active binding when the host sends tab_changed with the post-change document_id and origin", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/change", "change-bootstrap-1");
      const binding = boot.binding;
      const postChange = {
        ...binding,
        document_id: "doc-post-change",
        origin: "https://changed.example",
      };
      expect(
        (await port.control({ action: "host_event", event: "tab_changed", binding: postChange })).ok,
      ).toBe(true);
      await waitUntil(() => platform.contentRequests.some((entry) => msgType(entry) === "STOP_BANNER_HIDE"));
      expect((await popupStatus(runtime)).bindings).toEqual([]);
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.transcript.some((entry) => entry.type === "event" && entry.event === "tab_changed")).toBe(true);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("reports user_attached and bound=false after offline attach and rejects POPUP_ATTACH_ACTIVE_TAB with a mismatched tab_id", async () => {
    const ports: StdioNativePort[] = [];
    const platform = createTestPlatform(() => {
      const port = new StdioNativePort();
      ports.push(port);
      return port;
    });
    platform.tabs.set("12", {
      tab_id: "12",
      frame_id: "0",
      document_id: "doc-1",
      origin: "https://example.com",
      url: "https://example.com/page",
      title: "Example",
      document_token: "doc-token-12",
    });
    platform.activeTabId = "12";
    const runtime = createExtensionRuntime(platform);
    try {
      const offlineAttach = await runtime.handlePopupMessage({ type: "POPUP_ATTACH_ACTIVE_TAB", tab_id: "12" });
      expect(offlineAttach).toMatchObject({ ok: true, tab_id: "12", bound: false });
      const status = await popupStatus(runtime);
      expect(status.active_tab).toMatchObject({ tab_id: "12", attachment: "user_attached", bound: false });

      const mismatch = await runtime.handlePopupMessage({ type: "POPUP_ATTACH_ACTIVE_TAB", tab_id: "999" });
      expect(mismatch).toMatchObject({ ok: false, error: "Active tab changed before attach" });
      const afterMismatch = await popupStatus(runtime);
      expect(afterMismatch.active_tab).toMatchObject({ tab_id: "12", attachment: "user_attached", bound: false });
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("binds a created tab only for the committed document and rejects a replacement document before bindTab reads it (#3/F372/F487)", async () => {
    let replacementTab: LiveTabIdentity | undefined;
    let landedTabId: string | undefined;
    const { runtime, platform, port, ports } = await startRuntimeWithTab({
      onNavigateLanded: (landed, currentPlatform) => {
        // Simulate the tab silently navigating to a different document/origin before runtime.bindTab reads the live tab.
        landedTabId = landed.tab_id;
        replacementTab = {
          ...landed,
          document_id: "doc-replaced",
          origin: "https://replaced.example",
          url: "https://replaced.example/landed",
          document_token: "doc-token-replaced",
        };
        currentPlatform.tabs.set(landed.tab_id, replacementTab);
      },
    });
    try {
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/start", "replace-bootstrap-1");
      const created = await invokeHost(port, {
        tool: "tabs_create",
        arguments: { url: "https://example.com/approved" },
        call_id: "bound-create-replaced-1",
        binding: boot.binding,
      });
      expect(created.response_type).toBe("error");
      expect(created.code).toBe("identity_mismatch");
      const createdTabId = landedTabId as string;
      expect(createdTabId).toBeTruthy();
      expect(platform.closedTabIds).toContain(createdTabId);
      expect(platform.tabs.has(createdTabId)).toBe(false);
      expect(replacementTab?.document_id).toBe("doc-replaced");
      const bindings = (await popupStatus(runtime)).bindings;
      expect(bindings.some((entry) => entry.tab_id === createdTabId)).toBe(false);
      const snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.bindings.some((entry) => entry.binding.tab_id === createdTabId)).toBe(false);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("binds a Firefox synthetic-document tab with a pre-established CONTENT_READY document_token, runs read_page, and invalidates on a later token change (#6/F373)", async () => {
    const ports: StdioNativePort[] = [];
    const platform = createTestPlatform(() => {
      const port = new StdioNativePort();
      ports.push(port);
      return port;
    });
    const syntheticTab: LiveTabIdentity = {
      tab_id: "41",
      frame_id: "0",
      document_id: "doc-synthetic-41",
      origin: "https://example.com",
      url: "https://example.com/page",
      title: "Synthetic",
      native_document_id: false,
      document_token: "ready-doc-token",
    };
    platform.tabs.set("41", syntheticTab);
    platform.activeTabId = "41";
    const syntheticIdentity = async (tabId: string): Promise<LiveTabIdentity | null> =>
      tabId === "41" ? { ...(platform.tabs.get("41") ?? syntheticTab) } : null;
    platform.getTabIdentity = syntheticIdentity;
    platform.getActiveTab = async () => ({ ...(platform.tabs.get("41") ?? syntheticTab) });
    const runtime = createExtensionRuntime(platform);
    try {
      runtime.start();
      await waitUntil(() => ports.length === 1);
      const port = ports[0]!;
      await waitForHello(port);
      const attached = await runtime.handlePopupMessage({ type: "POPUP_ATTACH_ACTIVE_TAB" });
      expect(attached).toMatchObject({ ok: true, tab_id: "41", bound: true });
      const binding = (await popupStatus(runtime)).bindings[0] as BindingIdentity;
      expect(binding.tab_id).toBe("41");
      await waitUntil(() => platform.contentRequests.some((entry) => msgType(entry) === "STOP_BANNER_SHOW"));
      const read = await invokeHost(port, {
        tool: "read_page",
        arguments: {},
        call_id: "synthetic-ready-1",
        binding,
      });
      expect(read.response_type).toBe("result");
      expect(read.outcome).toBe("ok");

      const showCountBefore = platform.contentRequests.filter((entry) => msgType(entry) === "STOP_BANNER_SHOW").length;
      runtime.handleContentReady("41", "0", "different-doc-token");
      await waitForTranscript(
        port,
        (entry) => entry.type === "event" && entry.event === "tab_changed" && entry.binding_id === binding.binding_id,
      );
      expect((await popupStatus(runtime)).bindings).toEqual([]);
      const showCountAfter = platform.contentRequests.filter((entry) => msgType(entry) === "STOP_BANNER_SHOW").length;
      expect(showCountAfter).toBe(showCountBefore);
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });

  it("invokes abortDocumentScripts(tabId, documentId, bindingId) on stopTab, stopBinding and stopAll (#4/F374, F498)", async () => {
    const { runtime, platform, port, ports } = await startRuntimeWithTab();
    try {
      const boot = await bootstrapTab(runtime, platform, port, "https://example.com/stop-scripts", "stop-scripts-bootstrap-1");
      await waitUntil(() => platform.contentRequests.some((entry) => msgType(entry) === "STOP_BANNER_SHOW"));
      const stopped = runtime.stopTab(boot.tab.tab_id);
      expect(stopped).toHaveLength(1);
      await waitFor(async () => platform.documentScriptAborts.length === 1, 2_000, "stopTab abortDocumentScripts");
      expect(platform.documentScriptAborts[0]).toEqual({
        tabId: boot.tab.tab_id,
        documentId: boot.tab.document_id,
        bindingId: boot.binding.binding_id,
      });

      const second = await bootstrapTab(runtime, platform, port, "https://example.com/stop-scripts-2", "stop-scripts-bootstrap-2");
      await waitUntil(() => platform.contentRequests.some((entry) => msgType(entry) === "STOP_BANNER_SHOW"));
      const stoppedOne = runtime.stopBinding(second.binding.binding_id);
      expect(stoppedOne?.binding_id).toBe(second.binding.binding_id);
      await waitFor(async () => platform.documentScriptAborts.length === 2, 2_000, "stopBinding abortDocumentScripts");
      expect(platform.documentScriptAborts[1]).toEqual({
        tabId: second.tab.tab_id,
        documentId: second.tab.document_id,
        bindingId: second.binding.binding_id,
      });

      const third = await bootstrapTab(runtime, platform, port, "https://example.com/stop-scripts-3", "stop-scripts-bootstrap-3");
      await waitUntil(() => platform.contentRequests.some((entry) => msgType(entry) === "STOP_BANNER_SHOW"));
      const stoppedAll = runtime.stopAll();
      expect(stoppedAll).toHaveLength(1);
      await waitFor(async () => platform.documentScriptAborts.length === 3, 2_000, "stopAll abortDocumentScripts");
      expect(platform.documentScriptAborts[2]).toEqual({
        tabId: third.tab.tab_id,
        documentId: third.tab.document_id,
        bindingId: third.binding.binding_id,
      });
    } finally {
      runtime.stop();
      for (const p of ports) p.disconnect();
    }
  });
});

function findChromiumExecutable(): string | null {
  const candidates = [
    process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH,
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/usr/bin/google-chrome",
  ];
  for (const candidate of candidates) {
    if (candidate && fs.existsSync(candidate)) return candidate;
  }
  return null;
}

function deriveChromeExtensionIdFromKey(keyBase64: string): string {
  const digest = crypto.createHash("sha256").update(Buffer.from(keyBase64, "base64")).digest();
  let id = "";
  for (let index = 0; index < 16; index += 1) {
    const byte = digest[index] ?? 0;
    id += String.fromCharCode(97 + (byte >> 4));
    id += String.fromCharCode(97 + (byte & 0x0f));
  }
  return id;
}

interface CdpNode {
  nodeId: number;
  nodeName: string;
  attributes?: string[];
  shadowRoots?: CdpNode[];
  children?: CdpNode[];
}

function findCdpNode(node: CdpNode, predicate: (candidate: CdpNode) => boolean): CdpNode | null {
  if (predicate(node)) return node;
  for (const shadow of node.shadowRoots ?? []) {
    const found = findCdpNode(shadow, predicate);
    if (found) return found;
  }
  for (const child of node.children ?? []) {
    const found = findCdpNode(child, predicate);
    if (found) return found;
  }
  return null;
}

function attributeValue(node: CdpNode, name: string): string | null {
  const attrs = node.attributes ?? [];
  for (let index = 0; index + 1 < attrs.length; index += 2) {
    if (attrs[index] === name) return attrs[index + 1] ?? null;
  }
  return null;
}

interface CdpClient {
  send<T = Record<string, unknown>>(method: string, params?: Record<string, unknown>, sessionId?: string): Promise<T>;
  on(method: string, listener: (params: Record<string, unknown>, sessionId?: string) => void): void;
  close(): void;
}

async function connectCdp(port: number): Promise<CdpClient> {
  let wsUrl: string | null = null;
  for (let attempt = 0; attempt < 100 && wsUrl === null; attempt += 1) {
    try {
      const response = await fetch(`http://127.0.0.1:${port}/json/version`);
      const payload = (await response.json()) as { webSocketDebuggerUrl?: string };
      wsUrl = payload.webSocketDebuggerUrl ?? null;
    } catch {
      wsUrl = null;
    }
    if (wsUrl === null) await new Promise<void>((resolve) => setTimeout(resolve, 100));
  }
  if (wsUrl === null) throw new Error("Chromium DevTools endpoint did not become ready");
  const socket = new WebSocket(wsUrl);
  await new Promise<void>((resolve, reject) => {
    socket.addEventListener("open", () => resolve(), { once: true });
    socket.addEventListener("error", () => reject(new Error("CDP websocket failed to connect")), { once: true });
  });
  let nextId = 1;
  const pending = new Map<number, { resolve: (value: unknown) => void; reject: (error: Error) => void }>();
  const listeners = new Map<string, Array<(params: Record<string, unknown>, sessionId?: string) => void>>();
  socket.addEventListener("message", (event) => {
    const message = JSON.parse(String(event.data)) as {
      id?: number;
      method?: string;
      params?: Record<string, unknown>;
      sessionId?: string;
      result?: unknown;
      error?: { message?: string };
    };
    if (typeof message.id === "number") {
      const entry = pending.get(message.id);
      if (!entry) return;
      pending.delete(message.id);
      if (message.error) entry.reject(new Error(message.error.message ?? "CDP error"));
      else entry.resolve(message.result ?? {});
      return;
    }
    if (typeof message.method === "string") {
      for (const listener of listeners.get(message.method) ?? []) listener(message.params ?? {}, message.sessionId);
    }
  });
  return {
    send<T = Record<string, unknown>>(method: string, params: Record<string, unknown> = {}, sessionId?: string) {
      const id = nextId;
      nextId += 1;
      const frame: Record<string, unknown> = { id, method, params };
      if (sessionId !== undefined) frame.sessionId = sessionId;
      socket.send(JSON.stringify(frame));
      return new Promise<T>((resolve, reject) => {
        pending.set(id, { resolve: (value) => resolve(value as T), reject });
      });
    },
    on(method, listener) {
      const list = listeners.get(method) ?? [];
      list.push(listener);
      listeners.set(method, list);
    },
    close() {
      socket.close();
    },
  };
}

async function evaluate<T>(cdp: CdpClient, sessionId: string, expression: string): Promise<T> {
  const result = await cdp.send<{ result?: { value?: unknown }; exceptionDetails?: { text?: string; exception?: { description?: string } } }>(
    "Runtime.evaluate",
    { expression, awaitPromise: true, returnByValue: true },
    sessionId,
  );
  if (result.exceptionDetails) {
    throw new Error(`CDP evaluate failed: ${result.exceptionDetails.exception?.description ?? result.exceptionDetails.text ?? "unknown"}`);
  }
  return result.result?.value as T;
}

async function clickCenter(cdp: CdpClient, sessionId: string, x: number, y: number): Promise<void> {
  await cdp.send("Input.dispatchMouseEvent", { type: "mouseMoved", x, y }, sessionId);
  await cdp.send("Input.dispatchMouseEvent", { type: "mousePressed", x, y, button: "left", clickCount: 1 }, sessionId);
  await cdp.send("Input.dispatchMouseEvent", { type: "mouseReleased", x, y, button: "left", clickCount: 1 }, sessionId);
}

interface TargetInfo {
  targetId: string;
  type: string;
  title: string;
  url: string;
  attached: boolean;
}

async function waitForTarget(
  cdp: CdpClient,
  predicate: (target: TargetInfo) => boolean,
  timeoutMs = 10_000,
): Promise<TargetInfo> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const { targetInfos } = await cdp.send<{ targetInfos: TargetInfo[] }>("Target.getTargets");
    const match = targetInfos.find(predicate);
    if (match) return match;
    await new Promise<void>((resolve) => setTimeout(resolve, 50));
  }
  throw new Error("timed out waiting for Chromium target");
}

interface ControlSocketClient {
  request(message: Record<string, unknown>, timeoutMs?: number): Promise<Record<string, unknown>>;
  close(): void;
}

async function connectControlSocket(socketPath: string, timeoutMs = 5_000): Promise<ControlSocketClient> {
  const deadline = Date.now() + timeoutMs;
  let socket: net.Socket | null = null;
  while (socket === null) {
    try {
      const candidate = net.createConnection(socketPath);
      await new Promise<void>((resolve, reject) => {
        candidate.once("connect", () => resolve());
        candidate.once("error", (error) => reject(error));
      });
      socket = candidate;
    } catch {
      if (Date.now() > deadline) throw new Error(`fake host control socket ${socketPath} did not become ready`);
      await new Promise<void>((resolve) => setTimeout(resolve, 50));
    }
  }
  const activeSocket = socket;
  let buffer = "";
  let nextId = 1;
  const pending = new Map<string, (message: Record<string, unknown>) => void>();
  const events: Array<Record<string, unknown>> = [];
  activeSocket.on("data", (chunk: Buffer | string) => {
    buffer += chunk.toString();
    let newline = buffer.indexOf("\n");
    while (newline >= 0) {
      const line = buffer.slice(0, newline);
      buffer = buffer.slice(newline + 1);
      newline = buffer.indexOf("\n");
      if (line.trim().length === 0) continue;
      let parsed: unknown;
      try {
        parsed = JSON.parse(line);
      } catch {
        continue;
      }
      if (typeof parsed !== "object" || parsed === null) continue;
      const message = parsed as Record<string, unknown>;
      if (typeof message.id === "string") {
        const resolver = pending.get(message.id);
        if (resolver) {
          pending.delete(message.id);
          resolver(message);
          continue;
        }
      }
      events.push(message);
    }
  });
  return {
    request(message, requestTimeoutMs = 5_000) {
      const id = `suite-c-${nextId++}`;
      return new Promise<Record<string, unknown>>((resolve, reject) => {
        const timer = setTimeout(() => {
          pending.delete(id);
          reject(new Error(`timed out waiting for fake host control reply to ${JSON.stringify(message)}`));
        }, requestTimeoutMs);
        pending.set(id, (reply) => {
          clearTimeout(timer);
          resolve(reply);
        });
        activeSocket.write(`${JSON.stringify({ ...message, id })}\n`);
      });
    },
    close() {
      activeSocket.destroy();
    },
  };
}

async function waitForTranscriptViaControl(
  control: ControlSocketClient,
  predicate: (entry: Record<string, unknown>) => boolean,
  timeoutMs = 5_000,
): Promise<Record<string, unknown>> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const snapshot = await control.request({ action: "snapshot" });
    const transcript = (snapshot.snapshot as { transcript?: Array<Record<string, unknown>> } | undefined)?.transcript ?? [];
    const match = transcript.find(predicate);
    if (match) return match;
    await new Promise<void>((resolve) => setTimeout(resolve, 50));
  }
  throw new Error("timed out waiting for fake host transcript via control socket");
}

async function waitForDevToolsActivePort(userDataDir: string, timeoutMs = 10_000): Promise<number> {
  const portFile = path.join(userDataDir, "DevToolsActivePort");
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (fs.existsSync(portFile)) {
      const [firstLine] = fs.readFileSync(portFile, "utf8").split(/\r?\n/);
      const port = Number(firstLine?.trim());
      if (Number.isInteger(port) && port > 0) return port;
    }
    await new Promise<void>((resolve) => setTimeout(resolve, 50));
  }
  throw new Error("Chromium did not write DevToolsActivePort");
}

describe("Suite C: Playwright Chromium MV3 real-browser smoke", () => {
  const executablePath = findChromiumExecutable();
  const skipReason = executablePath === null ? "No Chromium binary found (set PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH)" : null;
  const tempBuildDir = tempDirectory("mv3-build");
  const userDataDir = tempDirectory("mv3-smoke");
  const chromeDir = path.join(tempBuildDir, "chrome");
  let server: http.Server | null = null;
  let child: ChildProcess | null = null;
  let cdp: CdpClient | null = null;
  let control: ControlSocketClient | null = null;
  const controlSocketPath = path.join(tempBuildDir, "fake-host-control.sock");
  const pageErrors: string[] = [];

  beforeAll(async () => {
    if (skipReason) return;
    await runBuildAll(tempBuildDir);
    const manifest = JSON.parse(fs.readFileSync(path.join(chromeDir, "manifest.json"), "utf8")) as { key?: string };
    expect(typeof manifest.key).toBe("string");
    expect(deriveChromeExtensionIdFromKey(manifest.key ?? "")).toBe(EXPECTED_CHROME_EXTENSION_ID);
    // Chromium discovers NativeMessagingHosts in its user data dir; allowed_origins proves the pinned manifest key.
    const nativeHostDir = path.join(userDataDir, "NativeMessagingHosts");
    fs.mkdirSync(nativeHostDir, { recursive: true });
    const hostWrapper = path.join(tempBuildDir, "akort-fake-host");
    const fakeHostScript = path.resolve(import.meta.dirname, "fake-host-bin.mjs");
    fs.writeFileSync(
      hostWrapper,
      `#!/bin/sh\nexec "${process.execPath}" "${fakeHostScript}" --control-socket "${controlSocketPath}"\n`,
      { mode: 0o755 },
    );
    fs.writeFileSync(
      path.join(nativeHostDir, "dev.akort.browser_host.json"),
      `${JSON.stringify(
        {
          name: "dev.akort.browser_host",
          description: "Akort fake native host for MV3 smoke tests",
          path: hostWrapper,
          type: "stdio",
          allowed_origins: [`chrome-extension://${EXPECTED_CHROME_EXTENSION_ID}/`],
        },
        null,
        2,
      )}\n`,
    );
  });

  afterAll(async () => {
    try {
      await cdp?.send("Browser.close").catch(() => undefined);
    } catch {
      // Browser may already be closed.
    }
    cdp?.close();
    control?.close();
    if (child && child.exitCode === null) child.kill("SIGTERM");
    if (server) await new Promise<void>((resolve) => server?.close(() => resolve()));
    removeDirectory(userDataDir);
    removeDirectory(tempBuildDir);
  });

  it.skipIf(skipReason !== null)(
    "loads the pinned-ID MV3 extension, exercises Attach/Detach in the real popup, renders the amber Stop banner and revokes it",
    async () => {
      const fixtureHtml = `<!doctype html>
<html lang="en">
  <head><meta charset="utf-8" /><title>Akort Fixture Page</title></head>
  <body>
    <h1 id="heading">Akort local fixture</h1>
    <button id="continue" type="button">Continue</button>
    <input id="secret" type="password" value="hunter2" />
  </body>
</html>`;
      server = http.createServer((_req, res) => {
        res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
        res.end(fixtureHtml);
      });
      await new Promise<void>((resolve) => server?.listen(0, "127.0.0.1", () => resolve()));
      const address = server.address();
      if (address === null || typeof address === "string") throw new Error("fixture server has no port");
      const fixtureOrigin = `http://127.0.0.1:${address.port}`;

      child = spawn(
        executablePath as string,
        [
          "--remote-debugging-port=0",
          "--headless=new",
          "--no-sandbox",
          "--disable-gpu",
          "--no-first-run",
          "--no-default-browser-check",
          `--user-data-dir=${userDataDir}`,
          `--disable-extensions-except=${chromeDir}`,
          `--load-extension=${chromeDir}`,
          "about:blank",
        ],
        { stdio: "ignore" },
      );
      const debugPort = await waitForDevToolsActivePort(userDataDir);
      cdp = await connectCdp(debugPort);
      control = await connectControlSocket(controlSocketPath);

      const runtimeErrors: string[] = [];
      cdp.on("Runtime.exceptionThrown", (params, sessionId) => {
        if (sessionId !== undefined) {
          const details = params.exceptionDetails as { exception?: { description?: string }; text?: string } | undefined;
          runtimeErrors.push(details?.exception?.description ?? details?.text ?? "exception");
        }
      });
      cdp.on("Runtime.consoleAPICalled", (params, sessionId) => {
        if (sessionId !== undefined && params.type === "error") {
          runtimeErrors.push(JSON.stringify(params.args ?? []));
        }
      });

      const workerTarget = await waitForTarget(
        cdp,
        (target) => target.type === "service_worker" && target.url === `chrome-extension://${EXPECTED_CHROME_EXTENSION_ID}/background.js`,
      );
      const extensionId = new URL(workerTarget.url).host;
      expect(extensionId).toBe(EXPECTED_CHROME_EXTENSION_ID);

      // Open the local fixture page as a normal tab.
      const fixtureTarget = await cdp.send<{ targetId: string }>("Target.createTarget", { url: `${fixtureOrigin}/` });
      const { sessionId: fixtureSession } = await cdp.send<{ sessionId: string }>("Target.attachToTarget", {
        targetId: fixtureTarget.targetId,
        flatten: true,
      });
      await cdp.send("Runtime.enable", {}, fixtureSession);
      await cdp.send("Page.enable", {}, fixtureSession);
      await new Promise<void>((resolve) => setTimeout(resolve, 300));
      await expect
        .poll(() => evaluate<string>(cdp as CdpClient, fixtureSession, "document.title"))
        .toBe("Akort Fixture Page");

      // Open an extension page to drive chrome.action.openPopup (the real action popup is not a tab).
      const openerTarget = await cdp.send<{ targetId: string }>("Target.createTarget", {
        url: `chrome-extension://${extensionId}/popup.html`,
      });
      const { sessionId: openerSession } = await cdp.send<{ sessionId: string }>("Target.attachToTarget", {
        targetId: openerTarget.targetId,
        flatten: true,
      });
      await cdp.send("Runtime.enable", {}, openerSession);
      await new Promise<void>((resolve) => setTimeout(resolve, 400));
      const cspResult = await evaluate<{ title: string; inlineBlocked: boolean }>(
        cdp,
        openerSession,
        `(() => {
          const script = document.createElement("script");
          script.textContent = "window.__akortInlineRan = true";
          document.documentElement.appendChild(script);
          return { title: document.title, inlineBlocked: window.__akortInlineRan !== true };
        })()`,
      );
      expect(cspResult.title).toBe("Akort");
      expect(cspResult.inlineBlocked).toBe(true);

      // Activate the fixture tab before opening the action popup; activating another tab closes the popup.
      await cdp.send("Target.activateTarget", { targetId: fixtureTarget.targetId });
      const popupOpened = await evaluate<string>(
        cdp,
        openerSession,
        "chrome.action.openPopup().then(() => 'opened', (error) => 'error: ' + String(error?.message ?? error))",
      );
      expect(popupOpened).toBe("opened");
      // Drive the real popup window through its own browser-level session; the action popup target has an own renderer.
      let popupWindowSession: string | undefined;
      for (let attempt = 0; attempt < 100 && popupWindowSession === undefined; attempt += 1) {
        for (const candidate of (await cdp.send<{ targetInfos: TargetInfo[] }>("Target.getTargets")).targetInfos) {
          if (candidate.type !== "page" || candidate.url !== `chrome-extension://${extensionId}/popup.html` || candidate.attached) continue;
          const attached = await cdp.send<{ sessionId: string }>("Target.attachToTarget", { targetId: candidate.targetId, flatten: true });
          try {
            await cdp.send("Runtime.enable", {}, attached.sessionId);
            const ready = await evaluate<string>(cdp, attached.sessionId, "document.readyState + '|' + document.title + '|' + (document.getElementById('connection-pill')?.textContent ?? '')");
            if (ready.startsWith("complete|Akort|")) {
              popupWindowSession = attached.sessionId;
              break;
            }
          } catch {
            // The popup target can rotate while Chrome finishes opening it.
          }
          await cdp.send("Target.detachFromTarget", { sessionId: attached.sessionId }).catch(() => undefined);
        }
        if (popupWindowSession === undefined) await new Promise<void>((resolve) => setTimeout(resolve, 50));
      }
      if (popupWindowSession === undefined) throw new Error("real action popup target did not become ready");

      await expect
        .poll(() =>
          evaluate<string>(
            cdp as CdpClient,
            popupWindowSession as string,
            "new Promise((resolve) => chrome.runtime.sendMessage({ type: 'POPUP_GET_STATUS' }, (status) => resolve(status?.active_tab?.tab_id ?? 'none')))",
          ),
        )
        .not.toBe("none");

      await expect
        .poll(() => evaluate<string>(cdp as CdpClient, popupWindowSession as string, "document.getElementById('connection-pill')?.textContent ?? ''"))
        .toBe("Native host connected");
      expect(await evaluate<string>(cdp, popupWindowSession, "document.title")).toBe("Akort");
      expect(await evaluate<string>(cdp, popupWindowSession, "document.getElementById('toggle-attach-button')?.textContent")).toBe(
        "Attach current tab",
      );

      const clickButton = async (buttonId: string): Promise<void> => {
        const rect = await evaluate<{ x: number; y: number; width: number; height: number }>(
          cdp as CdpClient,
          popupWindowSession,
          `(() => { const rect = document.getElementById(${JSON.stringify(buttonId)}).getBoundingClientRect(); return { x: rect.x, y: rect.y, width: rect.width, height: rect.height }; })()`,
        );
        await clickCenter(cdp as CdpClient, popupWindowSession, rect.x + rect.width / 2, rect.y + rect.height / 2);
      };

      await clickButton("toggle-attach-button");
      await expect
        .poll(() => evaluate<string>(cdp as CdpClient, popupWindowSession, "document.getElementById('toggle-attach-button')?.textContent"))
        .toBe("Detach tab");
      expect(await evaluate<string>(cdp, popupWindowSession, "document.getElementById('attachment-badge')?.textContent")).toBe("User attached");
      expect(await evaluate<string>(cdp, popupWindowSession, "document.getElementById('bindings-count')?.textContent")).toBe("1");

      await clickButton("toggle-attach-button");
      await expect
        .poll(() => evaluate<string>(cdp as CdpClient, popupWindowSession, "document.getElementById('toggle-attach-button')?.textContent"))
        .toBe("Attach current tab");
      expect(await evaluate<string>(cdp, popupWindowSession, "document.getElementById('bindings-count')?.textContent")).toBe("0");

      await clickButton("toggle-attach-button");
      await expect
        .poll(() => evaluate<string>(cdp as CdpClient, popupWindowSession, "document.getElementById('toggle-attach-button')?.textContent"))
        .toBe("Detach tab");

      // The content script mounted the Stop banner in the fixture page.
      await expect
        .poll(() =>
          evaluate<string>(cdp as CdpClient, fixtureSession, "document.querySelector('[data-akort-banner]')?.getAttribute('data-akort-banner') ?? 'missing'"),
        )
        .toBe("active");

      // Hostile page JS trying to hide the banner is reverted by the attribute observer.
      await evaluate<boolean>(
        cdp,
        fixtureSession,
        `(() => {
          const host = document.querySelector('[data-akort-banner]');
          host.style.setProperty('display', 'none', 'important');
          return true;
        })()`,
      );
      await expect
        .poll(() =>
          evaluate<string>(cdp as CdpClient, fixtureSession, "getComputedStyle(document.querySelector('[data-akort-banner]')).display"),
        )
        .toBe("block");

      const { root } = await cdp.send<{ root: CdpNode }>("DOM.getDocument", { depth: -1, pierce: true }, fixtureSession);
      const stopButton = findCdpNode(root, (node) => attributeValue(node, "data-akort-stop") === "true");
      expect(stopButton?.nodeName).toBe("BUTTON");
      if (!stopButton) throw new Error("Stop button was not found in the closed shadow root");
      const badgeNode = findCdpNode(root, (node) => attributeValue(node, "class") === "akort-badge");
      expect(badgeNode).not.toBeNull();

      const computedColor = async (node: CdpNode, property: "backgroundColor" | "borderTopColor"): Promise<string> => {
        const resolved = await cdp?.send<{ object: { objectId: string } }>("DOM.resolveNode", { nodeId: node.nodeId }, fixtureSession);
        if (!resolved?.object.objectId) throw new Error("could not resolve banner node");
        const result = await cdp?.send<{ result: { value?: unknown } }>(
          "Runtime.callFunctionOn",
          {
            objectId: resolved.object.objectId,
            functionDeclaration: `function () { return getComputedStyle(this).${property}; }`,
            returnByValue: true,
          },
          fixtureSession,
        );
        return String(result?.result.value ?? "");
      };
      expect(await computedColor(stopButton, "backgroundColor")).toBe("rgb(229, 169, 59)");
      expect(await computedColor(stopButton, "borderTopColor")).toBe("rgb(229, 169, 59)");
      if (badgeNode) expect(await computedColor(badgeNode, "backgroundColor")).toBe("rgb(229, 169, 59)");

      const controlClient = control as ControlSocketClient;
      const beforeStopSnapshot = await controlClient.request({ action: "snapshot" });
      const beforeStopData = beforeStopSnapshot.snapshot as {
        bindings?: Array<{ state?: string; binding?: Record<string, unknown> }>;
      };
      const activeBeforeStop = (beforeStopData.bindings ?? []).find((entry) => entry.state === "active");
      expect(activeBeforeStop).toBeDefined();
      const stoppedBinding: BindingIdentity = validateBindingIdentity(activeBeforeStop?.binding);

      const quads = await cdp.send<{ quads: number[][] }>("DOM.getContentQuads", { nodeId: stopButton.nodeId }, fixtureSession);
      const quad = quads.quads[0];
      if (!quad || quad.length < 8) throw new Error("Stop button has no content quad");
      const [qx0, qy0, qx1, qy1, qx2, qy2, qx3, qy3] = quad;
      const clickX = ((qx0 ?? 0) + (qx1 ?? 0) + (qx2 ?? 0) + (qx3 ?? 0)) / 4;
      const clickY = ((qy0 ?? 0) + (qy1 ?? 0) + (qy2 ?? 0) + (qy3 ?? 0)) / 4;
      await cdp.send("Page.bringToFront", {}, fixtureSession);
      await clickCenter(cdp, fixtureSession, clickX, clickY);
      await expect
        .poll(() =>
          evaluate<string>(cdp as CdpClient, fixtureSession, "document.querySelector('[data-akort-banner]')?.getAttribute('data-akort-banner') ?? 'missing'"),
        )
        .toBe("stopped");
      expect(await evaluate<boolean>(cdp, fixtureSession, "document.querySelector('[data-akort-banner]')?.getAttribute('data-akort-banner') === 'stopped'")).toBe(
        true,
      );

      await waitForTranscriptViaControl(
        controlClient,
        (entry) =>
          entry.type === "stop" &&
          entry.binding_id === stoppedBinding.binding_id,
      );
      await waitForTranscriptViaControl(
        controlClient,
        (entry) =>
          entry.type === "event" &&
          entry.event === "stopped" &&
          entry.binding_id === stoppedBinding.binding_id,
      );
      await waitForTranscriptViaControl(
        controlClient,
        (entry) =>
          entry.type === "unbind" &&
          entry.binding_id === stoppedBinding.binding_id,
      );
      const stoppedInvoke = await controlClient.request({
        action: "invoke",
        tool: "read_page",
        arguments: {},
        call_id: "smoke-stopped-invoke",
        binding: stoppedBinding,
      });
      expect(stoppedInvoke.ok).toBe(true);
      const stoppedEvent = await waitForTranscriptViaControl(
        controlClient,
        (entry) => entry.type === "host_invoke_reply" && entry.call_id === "smoke-stopped-invoke",
      );
      expect(stoppedEvent.response_type).toBe("error");
      expect(["stopped", "not_bound"]).toContain(stoppedEvent.code);

      expect(runtimeErrors).toEqual([]);
      expect(pageErrors).toEqual([]);
    },
    30_000,
  );
});

// SPDX-License-Identifier: AGPL-3.0-only
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { chromium, type BrowserContext } from "playwright-core";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import {
  StdioNativePort,
  removeDirectory,
  spawnRawFakeHost,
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
  type BindRequestBinding,
  type BindingIdentity,
} from "../src/core/protocol";
import { REDACTED_VALUE } from "../src/core/tools";

interface BuildModule {
  buildAll(): Promise<{ version: string; targets: Array<{ browser: string }> }>;
}

async function runBuildAll(): Promise<void> {
  const buildModule = (await import("../scripts/build.mjs" as string)) as BuildModule;
  await buildModule.buildAll();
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
});

interface TestPlatform extends BrowserPlatform {
  tabs: Map<string, LiveTabIdentity>;
  grouped: Set<string>;
  contentRequests: Array<{ tabId: string; frameId: string; message: unknown; signal: AbortSignal }>;
  contentAborts: string[];
  stopListeners: Set<(tabId: string) => void>;
  tabChangedListeners: Set<(tab: LiveTabIdentity) => void>;
  networkEntries: NetworkRequestEntry[];
  emitTabChanged(tab: LiveTabIdentity): void;
  emitStopRequested(tabId: string): void;
}

function createTestPlatform(portFactory: (hostName: string) => NativePort): TestPlatform {
  const tabs = new Map<string, LiveTabIdentity>();
  const grouped = new Set<string>();
  const contentRequests: Array<{ tabId: string; frameId: string; message: unknown; signal: AbortSignal }> = [];
  const contentAborts: string[] = [];
  const stopListeners = new Set<(tabId: string) => void>();
  const tabChangedListeners = new Set<(tab: LiveTabIdentity) => void>();
  const networkEntries: NetworkRequestEntry[] = [];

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
      };
      tabs.set(tabId, tab);
    }
    return tab;
  };

  const platform: TestPlatform = {
    browser: "chrome",
    extensionVersion: "0.1.0",
    profileId: "profile-1",
    tabs,
    grouped,
    contentRequests,
    contentAborts,
    stopListeners,
    tabChangedListeners,
    networkEntries,
    connectNative: (hostName) => portFactory(hostName),
    getTabIdentity: async (tabId) => tabs.get(tabId) ?? null,
    listTabs: async () => [...tabs.values()],
    createTab: async (url) => {
      const tabId = String(tabs.size + 100);
      const origin = url.startsWith("http") ? new URL(url).origin : "";
      const tab: LiveTabIdentity = {
        tab_id: tabId,
        frame_id: "0",
        document_id: `doc-create-${tabId}`,
        origin,
        url,
        title: "New tab",
      };
      tabs.set(tabId, tab);
      return tab;
    },
    ensureAkortTabGroup: async (tabId) => {
      ensureTab(tabId);
      grouped.add(tabId);
      return { groupId: "group-akort", nativeGroupSupported: true };
    },
    isTabInAkortGroup: async (tabId) => grouped.has(tabId),
    navigateTab: async (tabId, url) => {
      const current = ensureTab(tabId);
      const next: LiveTabIdentity = {
        ...current,
        document_id: `${current.document_id}-nav`,
        origin: new URL(url).origin,
        url,
      };
      tabs.set(tabId, next);
      return next;
    },
    resizeWindow: async (_tabId, width, height) => ({ width, height }),
    captureScreenshot: async (): Promise<Screenshot> => ({
      mime_type: "image/png",
      data_base64: "aGVsbG8=",
      width: 100,
      height: 80,
    }),
    sendContentMessage: async <T>(tabId: string, frameId: string, message: unknown, signal: AbortSignal): Promise<T> => {
      contentRequests.push({ tabId, frameId, message, signal });
      const request = message as ContentToolRequest;
      if (request.type === "TOOL_ABORT") {
        contentAborts.push(request.call_id);
        return null as T;
      }
      if (request.type === "STOP_BANNER_SHOW") {
        ensureTab(tabId);
        return null as T;
      }
      if (request.type === "STOP_BANNER_HIDE") return null as T;
      if (request.type !== "TOOL_EXEC") return null as T;
      const base = ensureTab(tabId);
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

async function waitUntil(predicate: () => boolean, timeoutMs = 5_000): Promise<void> {
  const start = Date.now();
  while (!predicate()) {
    if (Date.now() - start > timeoutMs) throw new Error("timed out waiting for condition");
    await new Promise<void>((resolve) => setTimeout(resolve, 5));
  }
}

describe("Suite B: ExtensionCoreRuntime wired to the real stdio fake host", () => {
  it("runs hello, bindTab, host-invoked tools, tab changes, Stop abort and host notifications end to end", async () => {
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
    });
    platform.networkEntries.push({
      request_id: "req-1",
      method: "GET",
      url: "https://example.com/api?page=2&token=abc123",
      status: 200,
      request_headers: { Accept: "application/json", Authorization: "Bearer super-secret", Cookie: "session=abc" },
      response_headers: { "Content-Type": "application/json", "Set-Cookie": "sid=xyz" },
      timestamp_ms: 1000,
      document_id: "doc-1",
      origin: "https://example.com",
    });

    const runtime = createExtensionRuntime(platform);
    try {
      runtime.start();
      await waitUntil(() => ports.length === 1);
      const port = ports[0];
      if (!port) throw new Error("runtime did not connect to the fake host");

      let snapshot = await port.control({ action: "snapshot" });
      const start = Date.now();
      while (snapshot.snapshot?.hello_received !== true) {
        if (Date.now() - start > 2_000) throw new Error("hello handshake was not received by the fake host");
        await new Promise<void>((resolve) => setTimeout(resolve, 5));
        snapshot = await port.control({ action: "snapshot" });
      }
      expect(snapshot.snapshot?.transcript[0]).toMatchObject({ type: "hello", browser: "chrome" });

      const status = await runtime.handlePopupMessage({ type: "POPUP_GET_STATUS" });
      expect(status).toMatchObject({
        connected: true,
        daemon_connected: true,
        browser: "chrome",
        host_name: "dev.akort.browser_host",
      });

      const request: BindRequestBinding = { ...bindIdentity };
      const bound = await runtime.bindTab(request);
      expect(bound.binding_id).toBe("bind-1");
      expect(bound.attachment).toBe("akort_tab_group");
      expect(platform.grouped.has("12")).toBe(true);
      expect(AKORT_TAB_GROUP_TITLE).toBe("Akort");
      expect(AKORT_TAB_GROUP_COLOR_HEX).toBe("#E5A93B");
      await waitUntil(() =>
        platform.contentRequests.some((entry) => (entry.message as ContentToolRequest).type === "STOP_BANNER_SHOW"),
      );

      expect(
        (
          await port.control({
            action: "invoke",
            tool: "read_page",
            arguments: {},
            call_id: "host-call-1",
            binding: bound,
          })
        ).ok,
      ).toBe(true);
      const readReply = await port.waitForControlEvent(
        (event) => event.event === "host_invoke_reply" && event.call_id === "host-call-1",
      );
      if (readReply.event !== "host_invoke_reply") throw new Error("unexpected control event");
      expect(readReply.outcome).toBe("ok");
      expect(readReply.response).toMatchObject({ call_id: "host-call-1", type: "result", outcome: "ok", binding: bound });
      expect((readReply.response.result as { title?: string }).title).toBe("Example");

      expect(
        (
          await port.control({
            action: "invoke",
            tool: "read_network_requests",
            arguments: {},
            call_id: "host-call-2",
            binding: bound,
          })
        ).ok,
      ).toBe(true);
      const networkReply = await port.waitForControlEvent(
        (event) => event.event === "host_invoke_reply" && event.call_id === "host-call-2",
      );
      if (networkReply.event !== "host_invoke_reply") throw new Error("unexpected control event");
      expect(networkReply.outcome).toBe("ok");
      const requests = (networkReply.response.result as { requests?: Array<Record<string, unknown>> }).requests ?? [];
      expect(requests[0]?.request_headers).toMatchObject({
        Accept: "application/json",
        Authorization: REDACTED_VALUE,
        Cookie: REDACTED_VALUE,
      });
      expect(String(requests[0]?.url)).not.toContain("abc123");

      const pendingBinding: BindingIdentity = { ...bound, external_origin_approval: "pending" };
      expect(
        (
          await port.control({
            action: "invoke",
            tool: "navigate",
            arguments: { url: "https://external.example/start" },
            call_id: "host-call-3",
            binding: pendingBinding,
          })
        ).ok,
      ).toBe(true);
      const approvalReply = await port.waitForControlEvent(
        (event) => event.event === "host_invoke_reply" && event.call_id === "host-call-3",
      );
      if (approvalReply.event !== "host_invoke_reply") throw new Error("unexpected control event");
      expect(approvalReply.outcome).toBe("approval_request");
      expect(approvalReply.response).toMatchObject({
        outcome: "approval_request",
        approval_request: {
          kind: "browser_origin_approval",
          target_origin: "https://external.example",
          tool: "navigate",
          binding_id: "bind-1",
        },
      });

      const changedTab: LiveTabIdentity = {
        tab_id: "12",
        frame_id: "0",
        document_id: "doc-2",
        origin: "https://example.com",
        url: "https://example.com/next",
        title: "Next",
      };
      platform.tabs.set("12", changedTab);
      platform.emitTabChanged(changedTab);
      const tabChangedEvent = await port.waitForControlEvent(
        (event) => event.event === "transcript" && event.entry.type === "event" && event.entry.event === "tab_changed",
      );
      if (tabChangedEvent.event !== "transcript") throw new Error("unexpected control event");
      expect(tabChangedEvent.entry).toMatchObject({ type: "event", event: "tab_changed", binding_id: "bind-1" });

      expect(
        (
          await port.control({
            action: "invoke",
            tool: "read_page",
            arguments: {},
            call_id: "host-call-4",
            binding: bound,
          })
        ).ok,
      ).toBe(true);
      const staleReply = await port.waitForControlEvent(
        (event) => event.event === "host_invoke_reply" && event.call_id === "host-call-4",
      );
      if (staleReply.event !== "host_invoke_reply") throw new Error("unexpected control event");
      expect(staleReply.response_type).toBe("error");
      expect(staleReply.code).toBe("identity_mismatch");

      platform.tabs.set("12", {
        tab_id: "12",
        frame_id: "0",
        document_id: "doc-3",
        origin: "https://example.com",
        url: "https://example.com/third",
        title: "Third",
      });
      const secondBinding = await runtime.bindTab({ ...bindIdentity, document_id: "doc-3" });
      expect(secondBinding.binding_id).toBe("bind-2");
      await waitUntil(
        () =>
          platform.contentRequests.filter((entry) => (entry.message as ContentToolRequest).type === "STOP_BANNER_SHOW")
            .length >= 2,
      );

      expect(
        (
          await port.control({
            action: "invoke",
            tool: "computer",
            arguments: { action: "wait", ms: 10_000 },
            call_id: "host-call-5",
            binding: secondBinding,
          })
        ).ok,
      ).toBe(true);
      await waitUntil(() =>
        platform.contentRequests.some((entry) => {
          const message = entry.message as ContentToolRequest;
          return message.type === "TOOL_EXEC" && message.call_id === "host-call-5";
        }),
      );

      const stopStarted = Date.now();
      platform.emitStopRequested("12");
      const stopReply = await port.waitForControlEvent(
        (event) => event.event === "host_invoke_reply" && event.call_id === "host-call-5",
      );
      expect(Date.now() - stopStarted).toBeLessThan(2_000);
      if (stopReply.event !== "host_invoke_reply") throw new Error("unexpected control event");
      expect(stopReply.response_type).toBe("error");
      expect(stopReply.code).toBe("stopped");
      expect(platform.contentAborts).toContain("host-call-5");

      const stoppedEvent = await port.waitForControlEvent(
        (event) => event.event === "transcript" && event.entry.type === "event" && event.entry.event === "stopped",
      );
      if (stoppedEvent.event !== "transcript") throw new Error("unexpected control event");
      expect(stoppedEvent.entry).toMatchObject({ type: "event", event: "stopped", binding_id: "bind-2" });
      const stopTranscript = await port.waitForControlEvent(
        (event) => event.event === "transcript" && event.entry.type === "stop",
      );
      if (stopTranscript.event !== "transcript") throw new Error("unexpected control event");
      expect(stopTranscript.entry).toMatchObject({ type: "stop", binding_id: "bind-2" });
      const unbindTranscript = await port.waitForControlEvent(
        (event) => event.event === "transcript" && event.entry.type === "unbind",
      );
      if (unbindTranscript.event !== "transcript") throw new Error("unexpected control event");
      expect(unbindTranscript.entry).toMatchObject({ type: "unbind", binding_id: "bind-2" });

      snapshot = await port.control({ action: "snapshot" });
      expect(snapshot.snapshot?.bindings.some((entry) => entry.binding.binding_id === "bind-2")).toBe(false);

      expect(
        (
          await port.control({
            action: "invoke",
            tool: "read_page",
            arguments: {},
            call_id: "host-call-6",
            binding: secondBinding,
          })
        ).ok,
      ).toBe(true);
      const postStopReply = await port.waitForControlEvent(
        (event) => event.event === "host_invoke_reply" && event.call_id === "host-call-6",
      );
      if (postStopReply.event !== "host_invoke_reply") throw new Error("unexpected control event");
      expect(postStopReply.response_type).toBe("error");
      expect(postStopReply.code).toBe("stopped");
    } finally {
      runtime.stop();
      for (const port of ports) port.disconnect();
    }
  });

  it("rejects a call to a still-registered stopped binding with stopped", async () => {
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
    });
    const runtime = createExtensionRuntime(platform);
    try {
      runtime.start();
      await waitUntil(() => ports.length === 1);
      const port = ports[0];
      if (!port) throw new Error("runtime did not connect");
      const start = Date.now();
      let snapshot = await port.control({ action: "snapshot" });
      while (snapshot.snapshot?.hello_received !== true) {
        if (Date.now() - start > 2_000) throw new Error("hello handshake was not received");
        await new Promise<void>((resolve) => setTimeout(resolve, 5));
        snapshot = await port.control({ action: "snapshot" });
      }
      const bound = await runtime.bindTab({ ...bindIdentity });
      expect(bound.binding_id).toBe("bind-1");
      expect((await port.control({ action: "host_stop", binding: bound })).ok).toBe(true);
      await waitUntil(() => platform.contentRequests.some((entry) => (entry.message as ContentToolRequest).type === "STOP_BANNER_HIDE"));
      const afterStop = await port.control({ action: "invoke", tool: "read_page", arguments: {}, call_id: "stop-call-1", binding: bound });
      expect(afterStop.ok).toBe(true);
      const reply = await port.waitForControlEvent(
        (event) => event.event === "host_invoke_reply" && event.call_id === "stop-call-1",
      );
      if (reply.event !== "host_invoke_reply") throw new Error("unexpected control event");
      expect(reply.response_type).toBe("error");
      expect(reply.code).toBe("stopped");
    } finally {
      runtime.stop();
      for (const port of ports) port.disconnect();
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

describe("Suite C: Playwright Chromium MV3 real-browser smoke", () => {
  const executablePath = findChromiumExecutable();
  const skipReason = executablePath === null ? "No Chromium binary found (set PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH)" : null;
  const extensionRoot = path.resolve(import.meta.dirname, "..");
  const chromeDir = path.join(extensionRoot, "dist", "chrome");
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "akort-mv3-smoke-"));
  let context: BrowserContext | null = null;
  let server: http.Server | null = null;
  const pageErrors: string[] = [];

  beforeAll(async () => {
    if (skipReason) return;
    await runBuildAll();
  });

  afterAll(async () => {
    if (context) await context.close();
    if (server) await new Promise<void>((resolve) => server?.close(() => resolve()));
    removeDirectory(userDataDir);
  });

  it.skipIf(skipReason !== null)(
    "loads the MV3 service worker, runs content.js, renders popup under strict CSP and revokes the Stop banner",
    async () => {
      context = await chromium.launchPersistentContext(userDataDir, {
        executablePath: executablePath ?? undefined,
        headless: false,
        args: [
          "--headless=new",
          "--no-sandbox",
          "--disable-gpu",
          `--disable-extensions-except=${chromeDir}`,
          `--load-extension=${chromeDir}`,
        ],
      });
      context.on("weberror", (error) => {
        pageErrors.push(error.error().message);
      });
      let [worker] = context.serviceWorkers();
      if (!worker) worker = await context.waitForEvent("serviceworker", { timeout: 15_000 });
      const extensionId = new URL(worker.url()).host;
      expect(extensionId).toMatch(/^[a-p]{32}$/);
      const idDigest = crypto.createHash("sha256").update(path.resolve(chromeDir), "utf8").digest();
      let derivedId = "";
      for (let index = 0; index < 16; index += 1) {
        const byte = idDigest[index] ?? 0;
        derivedId += String.fromCharCode(97 + (byte >> 4));
        derivedId += String.fromCharCode(97 + (byte & 0x0f));
      }
      expect(extensionId).toBe(derivedId);
      expect(worker.url()).toContain("background.js");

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

      const page = await context.newPage();
      const pageConsoleErrors: string[] = [];
      page.on("pageerror", (error) => pageConsoleErrors.push(error.message));
      await page.goto(`${fixtureOrigin}/`);
      expect(await page.title()).toBe("Akort Fixture Page");

      const popup = await context.newPage();
      const popupConsoleErrors: string[] = [];
      popup.on("console", (message) => {
        if (message.type() === "error") popupConsoleErrors.push(message.text());
      });
      popup.on("pageerror", (error) => popupConsoleErrors.push(error.message));
      await popup.goto(`chrome-extension://${extensionId}/popup.html`);
      await popup.waitForLoadState("domcontentloaded");
      expect(await popup.title()).toBe("Akort");
      await expect.poll(() => popup.locator("h1.brand-title").textContent()).toBe("Akort");
      expect(await popup.locator("#connection-pill").textContent()).not.toBe("");
      expect(await popup.locator("#toggle-attach-button").textContent()).toBe("Attach current tab");
      expect(await popup.locator("#stop-all-button").isDisabled()).toBe(true);

      const tabs = await popup.evaluate(async () => {
        const chromeApi = (globalThis as unknown as { chrome: { tabs: { query(query: Record<string, never>): Promise<Array<{ id?: number; url?: string }>> } } }).chrome;
        return chromeApi.tabs.query({});
      });
      const fixtureTab = tabs.find((tab) => tab.url?.startsWith(fixtureOrigin));
      expect(fixtureTab?.id).toBeTypeOf("number");
      if (fixtureTab?.id === undefined) throw new Error("fixture tab is missing");

      const binding: BindingIdentity = {
        binding_id: "b-smoke-1",
        actor_id: "actor-smoke",
        mission_id: "mission-smoke",
        profile_id: "profile-smoke",
        tab_id: String(fixtureTab.id),
        frame_id: "0",
        document_id: "doc-smoke-1",
        origin: fixtureOrigin,
        attachment: "akort_tab_group",
        external_origin_approval: "not_required",
      };

      await popup.evaluate(async ({ tabId, binding: targetBinding }) => {
        const chromeApi = (globalThis as unknown as {
          chrome: { tabs: { sendMessage(tabId: number, message: unknown, options: { frameId: number }): Promise<unknown> } };
        }).chrome;
        await chromeApi.tabs.sendMessage(tabId, { type: "STOP_BANNER_SHOW", binding: targetBinding }, { frameId: 0 });
      }, { tabId: fixtureTab.id, binding });

      await page.bringToFront();
      const hostInfo = await page.evaluate(() => {
        const hostElement = document.querySelector("[data-akort-banner]");
        return hostElement ? hostElement.getAttribute("data-akort-banner") : null;
      });
      expect(hostInfo).toBe("active");

      const readPage = await popup.evaluate(async ({ tabId, binding: targetBinding }) => {
        const chromeApi = (globalThis as unknown as {
          chrome: { tabs: { sendMessage(tabId: number, message: unknown, options: { frameId: number }): Promise<unknown> } };
        }).chrome;
        return chromeApi.tabs.sendMessage(
          tabId,
          { type: "TOOL_EXEC", call_id: "smoke-read-page", tool: "read_page", arguments: {}, binding: targetBinding },
          { frameId: 0 },
        );
      }, { tabId: fixtureTab.id, binding });
      expect(readPage).toMatchObject({
        type: "TOOL_RESULT",
        call_id: "smoke-read-page",
        document_id: "doc-smoke-1",
        origin: fixtureOrigin,
      });
      const readResult = readPage as { result?: { title?: string; elements?: Array<{ name?: string }> } };
      expect(readResult.result?.title).toBe("Akort Fixture Page");
      expect(readResult.result?.elements?.some((element) => element.name === "Continue")).toBe(true);

      const passwordRead = await popup.evaluate(async ({ tabId, binding: targetBinding }) => {
        const chromeApi = (globalThis as unknown as {
          chrome: { tabs: { sendMessage(tabId: number, message: unknown, options: { frameId: number }): Promise<unknown> } };
        }).chrome;
        return chromeApi.tabs.sendMessage(
          tabId,
          {
            type: "TOOL_EXEC",
            call_id: "smoke-form-input",
            tool: "form_input",
            arguments: { selector: "#secret", value: "correct horse" },
            binding: targetBinding,
          },
          { frameId: 0 },
        );
      }, { tabId: fixtureTab.id, binding });
      expect(passwordRead).toMatchObject({ type: "TOOL_RESULT", call_id: "smoke-form-input", result: { tag: "input", type: "password", value: REDACTED_VALUE } });

      const cdp = await context.newCDPSession(page);
      const { root } = await cdp.send("DOM.getDocument", { depth: -1, pierce: true });
      interface CdpNode {
        nodeId: number;
        nodeName: string;
        attributes?: string[];
        shadowRoots?: CdpNode[];
        children?: CdpNode[];
      }
      const findNode = (node: CdpNode, predicate: (candidate: CdpNode) => boolean): CdpNode | null => {
        if (predicate(node)) return node;
        for (const shadow of node.shadowRoots ?? []) {
          const found = findNode(shadow, predicate);
          if (found) return found;
        }
        for (const child of node.children ?? []) {
          const found = findNode(child, predicate);
          if (found) return found;
        }
        return null;
      };
      const bannerShadow = findNode(root as CdpNode, (node) => node.attributes?.includes("akort-banner") ?? false);
      expect(bannerShadow).not.toBeNull();
      expect(bannerShadow?.attributes).toContain("akort-banner");
      const stopButton = findNode(root as CdpNode, (node) => node.attributes?.includes("data-akort-stop") ?? false);
      expect(stopButton?.nodeName).toBe("BUTTON");
      if (!stopButton) throw new Error("Stop button was not found in the closed shadow root");
      const stopBox = await cdp.send("DOM.getBoxModel", { nodeId: stopButton.nodeId });
      const stopInner = findNode(root as CdpNode, (node) => node.attributes?.includes("akort-banner") ?? false);
      if (!stopInner) throw new Error("inner banner node is missing");
      const bannerBox = await cdp.send("DOM.getBoxModel", { nodeId: stopInner.nodeId });
      expect(bannerBox.model.height).toBeGreaterThan(20);
      const stopQuad = await cdp.send("DOM.getContentQuads", { nodeId: stopButton.nodeId });
      const quad = stopQuad.quads[0];
      if (!quad || quad.length < 8) throw new Error("Stop button has no content quad");
      const [qx0, qy0, qx1, qy1, qx2, qy2, qx3, qy3] = quad;
      const clickX = ((qx0 ?? 0) + (qx1 ?? 0) + (qx2 ?? 0) + (qx3 ?? 0)) / 4;
      const clickY = ((qy0 ?? 0) + (qy1 ?? 0) + (qy2 ?? 0) + (qy3 ?? 0)) / 4;
      expect(stopBox.model.width).toBeGreaterThan(30);
      await page.mouse.click(clickX, clickY);
      await expect
        .poll(() =>
          page.evaluate(() => document.querySelector("[data-akort-banner]")?.getAttribute("data-akort-banner") ?? "missing"),
        )
        .toBe("stopped");
      const insideBanner = await cdp.send("DOM.getBoxModel", { nodeId: stopButton.nodeId });
      expect(insideBanner.model.height).toBeGreaterThan(0);

      const styles = await page.evaluate(() => {
        const hostElement = document.querySelector("[data-akort-banner]");
        const computed = hostElement ? getComputedStyle(hostElement) : null;
        return {
          hasHost: hostElement !== null,
          display: computed?.display ?? null,
        };
      });
      expect(styles.hasHost).toBe(true);

      await popup.evaluate(async ({ tabId, binding: targetBinding }) => {
        const chromeApi = (globalThis as unknown as {
          chrome: { tabs: { sendMessage(tabId: number, message: unknown, options: { frameId: number }): Promise<unknown> } };
        }).chrome;
        await chromeApi.tabs.sendMessage(tabId, { type: "STOP_BANNER_HIDE", binding_id: targetBinding.binding_id }, { frameId: 0 });
      }, { tabId: fixtureTab.id, binding });
      await expect
        .poll(() => page.evaluate(() => document.querySelector("[data-akort-banner]") === null))
        .toBe(true);

      expect(pageConsoleErrors).toEqual([]);
      expect(popupConsoleErrors).toEqual([]);
      expect(pageErrors).toEqual([]);
    },
  );
});

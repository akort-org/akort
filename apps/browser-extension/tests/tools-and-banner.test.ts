// SPDX-License-Identifier: AGPL-3.0-only
// @vitest-environment jsdom
import { afterEach, describe, expect, it } from "vitest";
import {
  BROWSER_TOOLS,
  MAX_FRAME_BYTES,
  ProtocolError,
  type BindingIdentity,
  type BrowserTool,
  type ErrorCode,
  type JsonObject,
  type JsonValue,
} from "../src/core/protocol";
import type {
  BrowserPlatform,
  ConsoleEntry,
  ContentToolRequest,
  LiveTabIdentity,
  NetworkRequestEntry,
  Screenshot,
} from "../src/core/platform";
import {
  REDACTED_VALUE,
  ToolDispatcher,
  dispatchBrowserTool,
  redactNetworkRequests,
  validateNavigationUrl,
  type ToolDispatchResult,
  type ToolDispatcherDeps,
} from "../src/core/tools";
import { StopBannerController } from "../src/core/stop-banner";

const binding: BindingIdentity = {
  binding_id: "b1",
  actor_id: "actor-1",
  mission_id: "mission-1",
  profile_id: "profile-1",
  tab_id: "12",
  frame_id: "0",
  document_id: "doc-1",
  origin: "https://example.com",
  attachment: "akort_tab_group",
  external_origin_approval: "not_required",
};

function expectProtocolError(fn: () => unknown, code: ErrorCode): ProtocolError {
  try {
    fn();
  } catch (error) {
    expect(error).toBeInstanceOf(ProtocolError);
    expect((error as ProtocolError).code).toBe(code);
    return error as ProtocolError;
  }
  throw new Error(`expected ProtocolError(${code})`);
}

async function expectProtocolErrorAsync(fn: () => Promise<unknown>, code: ErrorCode): Promise<ProtocolError> {
  try {
    await fn();
  } catch (error) {
    expect(error).toBeInstanceOf(ProtocolError);
    expect((error as ProtocolError).code).toBe(code);
    return error as ProtocolError;
  }
  throw new Error(`expected ProtocolError(${code})`);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function tabIdentity(overrides: Partial<LiveTabIdentity> = {}): LiveTabIdentity {
  return {
    tab_id: "12",
    frame_id: "0",
    document_id: "doc-1",
    origin: "https://example.com",
    url: "https://example.com/page",
    title: "Example",
    ...overrides,
  };
}

function networkEntry(overrides: Partial<NetworkRequestEntry> = {}): NetworkRequestEntry {
  return {
    request_id: "req-1",
    method: "GET",
    url: "https://example.com/api?page=2&token=abc123&api_key=secret-key",
    status: 200,
    request_headers: {
      Accept: "application/json",
      Authorization: "Bearer super-secret",
      Cookie: "session=abc",
      "X-Api-Key": "key-123",
    },
    response_headers: {
      "Content-Type": "application/json",
      "Set-Cookie": "sid=xyz; HttpOnly",
      "X-Custom-Token": "tok",
    },
    timestamp_ms: 1000,
    document_id: "doc-1",
    origin: "https://example.com",
    ...overrides,
  };
}

function consoleEntry(overrides: Partial<ConsoleEntry> = {}): ConsoleEntry {
  return {
    level: "log",
    text: "hello",
    timestamp_ms: 123,
    document_id: "doc-1",
    origin: "https://example.com",
    ...overrides,
  };
}

interface FakePlatform extends BrowserPlatform {
  tabs: Map<string, LiveTabIdentity>;
  createdUrls: string[];
  groupedTabs: string[];
  navigated: Array<{ tabId: string; url: string }>;
  resized: Array<{ tabId: string; width: number; height: number }>;
  contentMessages: Array<{ tabId: string; frameId: string; message: unknown; signal: AbortSignal }>;
  scripts: Array<{ tabId: string; frameId: string; documentId: string; code: string; signal: AbortSignal }>;
  screenshotCalls: number;
  consoleEntries: ConsoleEntry[];
  networkEntries: NetworkRequestEntry[];
  screenshotFactory: () => Screenshot;
  executeResult: unknown;
  contentHandler: ((message: unknown, signal: AbortSignal) => Promise<unknown> | unknown) | undefined;
  nextCreateTabId: number;
  nextDocumentId: number;
}

function createFakePlatform(overrides: Partial<FakePlatform> = {}): FakePlatform {
  const tabs = new Map<string, LiveTabIdentity>([[binding.tab_id, tabIdentity()]]);
  const platform: FakePlatform = {
    browser: "chrome",
    extensionVersion: "0.1.0",
    profileId: "profile-1",
    tabs,
    createdUrls: [],
    groupedTabs: [],
    navigated: [],
    resized: [],
    contentMessages: [],
    scripts: [],
    screenshotCalls: 0,
    consoleEntries: [],
    networkEntries: [],
    screenshotFactory: () => ({ mime_type: "image/png", data_base64: "aGVsbG8=", width: 100, height: 80 }),
    executeResult: { value: 42 },
    contentHandler: undefined,
    nextCreateTabId: 20,
    nextDocumentId: 2,
    connectNative: () => ({
      postMessage: () => {},
      disconnect: () => {},
      onMessage: () => () => {},
      onDisconnect: () => () => {},
    }),
    getTabIdentity: async (tabId) => tabs.get(tabId) ?? null,
    listTabs: async () => [...tabs.values()],
    createTab: async (url) => {
      const tabId = String(platform.nextCreateTabId++);
      platform.createdUrls.push(url);
      const created = tabIdentity({
        tab_id: tabId,
        document_id: `doc-create-${tabId}`,
        origin: url.startsWith("http") ? new URL(url).origin : "null",
        url,
        title: "New tab",
      });
      tabs.set(tabId, created);
      return created;
    },
    ensureAkortTabGroup: async (tabId) => {
      platform.groupedTabs.push(tabId);
      return { groupId: `group-${tabId}`, nativeGroupSupported: true };
    },
    isTabInAkortGroup: async (tabId) => platform.groupedTabs.includes(tabId),
    navigateTab: async (tabId, url) => {
      platform.navigated.push({ tabId, url });
      const next = tabIdentity({
        tab_id: tabId,
        document_id: `doc-nav-${platform.nextDocumentId++}`,
        origin: new URL(url).origin,
        url,
      });
      tabs.set(tabId, next);
      return next;
    },
    resizeWindow: async (tabId, width, height) => {
      platform.resized.push({ tabId, width, height });
      return { width, height };
    },
    captureScreenshot: async () => {
      platform.screenshotCalls += 1;
      return platform.screenshotFactory();
    },
    sendContentMessage: async <T>(tabId: string, frameId: string, message: unknown, signal: AbortSignal) => {
      platform.contentMessages.push({ tabId, frameId, message, signal });
      if (platform.contentHandler) return (await platform.contentHandler(message, signal)) as T;
      const req = message as ContentToolRequest;
      if (req.type === "TOOL_EXEC") {
        const reply = {
          type: "TOOL_RESULT",
          call_id: req.call_id,
          result: { ok: true, tool: req.tool },
          document_id: req.binding.document_id,
          origin: req.binding.origin,
        };
        return reply as T;
      }
      throw new Error("unexpected message");
    },
    executePageScript: async (tabId, frameId, documentId, code, signal) => {
      platform.scripts.push({ tabId, frameId, documentId, code, signal });
      return platform.executeResult;
    },
    getConsoleMessages: async () => platform.consoleEntries,
    getNetworkRequests: async () => platform.networkEntries,
    onTabChanged: () => () => {},
    onTabClosed: () => () => {},
    onStopRequested: () => () => {},
    ...overrides,
  };
  return platform;
}

function createDeps(platform: FakePlatform, managedTabIds: string[] = [binding.tab_id]): ToolDispatcherDeps {
  return {
    platform,
    listManagedTabIds: () => managedTabIds,
    getTabAttachment: async (tabId) => (managedTabIds.includes(tabId) ? "akort_tab_group" : null),
    ensureAkortTabGroup: (tabId) => platform.ensureAkortTabGroup(tabId),
  };
}

async function dispatch(
  platform: FakePlatform,
  tool: BrowserTool,
  args: JsonObject = {},
  options: { binding?: BindingIdentity; signal?: AbortSignal; managedTabIds?: string[] } = {},
): Promise<ToolDispatchResult> {
  const useBinding = options.binding ?? binding;
  const req = { call_id: "call-1", tool, arguments: args, binding: useBinding };
  if (options.signal) {
    return dispatchBrowserTool(createDeps(platform, options.managedTabIds ?? [useBinding.tab_id]), req, options.signal);
  }
  return dispatchBrowserTool(createDeps(platform, options.managedTabIds ?? [useBinding.tab_id]), req, new AbortController().signal);
}

function okResult(result: ToolDispatchResult): JsonValue {
  if (result.outcome !== "ok") throw new Error(`expected ok outcome, got ${result.outcome}`);
  return result.result;
}

function okObject(result: ToolDispatchResult): JsonObject {
  const value = okResult(result);
  if (!isRecord(value)) throw new Error("expected object result");
  return value as JsonObject;
}

describe("redactNetworkRequests", () => {
  it("redacts sensitive headers in requests and responses and sensitive query params", () => {
    const [redacted] = redactNetworkRequests([networkEntry()]);
    expect(redacted).toBeDefined();
    const entry = redacted as JsonObject;
    const url = String(entry.url);
    expect(url).toContain("page=2");
    expect(url).toContain(`token=${encodeURIComponent(REDACTED_VALUE)}`);
    expect(url).toContain(`api_key=${encodeURIComponent(REDACTED_VALUE)}`);
    expect(url).not.toContain("abc123");
    expect(url).not.toContain("secret-key");
    const reqHeaders = entry.request_headers as JsonObject;
    expect(reqHeaders.Accept).toBe("application/json");
    expect(reqHeaders.Authorization).toBe(REDACTED_VALUE);
    expect(reqHeaders.Cookie).toBe(REDACTED_VALUE);
    expect(reqHeaders["X-Api-Key"]).toBe(REDACTED_VALUE);
    const resHeaders = entry.response_headers as JsonObject;
    expect(resHeaders["Content-Type"]).toBe("application/json");
    expect(resHeaders["Set-Cookie"]).toBe(REDACTED_VALUE);
    expect(resHeaders["X-Custom-Token"]).toBe(REDACTED_VALUE);
  });

  it("strips embedded URL credentials by default", () => {
    const entry = networkEntry({ url: "https://user:pass@example.com/a?q=ok&session=s1&signature=sig" });
    const [redacted] = redactNetworkRequests([entry]);
    const url = String((redacted as JsonObject).url);
    expect(url).not.toContain("user");
    expect(url).not.toContain("pass");
    expect(url).toContain("q=ok");
    expect(url).not.toContain("s1");
    expect(url).toContain(`session=${encodeURIComponent(REDACTED_VALUE)}`);
    expect(url).toContain(`signature=${encodeURIComponent(REDACTED_VALUE)}`);
  });

  it("keeps raw values when includeSensitive is true", () => {
    const [redacted] = redactNetworkRequests([networkEntry()], true);
    const entry = redacted as JsonObject;
    expect(String(entry.url)).toContain("token=abc123");
    expect((entry.request_headers as JsonObject).Authorization).toBe("Bearer super-secret");
    expect((entry.response_headers as JsonObject)["Set-Cookie"]).toBe("sid=xyz; HttpOnly");
  });
});

describe("validateNavigationUrl", () => {
  it("accepts http and https URLs and returns normalized url and origin", () => {
    expect(validateNavigationUrl("https://example.com/path?q=1")).toEqual({
      url: "https://example.com/path?q=1",
      origin: "https://example.com",
    });
    expect(validateNavigationUrl("HTTP://Example.COM:80/")).toEqual({
      url: "http://example.com/",
      origin: "http://example.com",
    });
  });

  it.each(["javascript:alert(1)", "file:///etc/passwd", "data:text/html,hi", "chrome://settings", "chrome-extension://abc/page.html", "moz-extension://abc/page.html", "about:blank"])(
    "rejects %s",
    (raw) => {
      expectProtocolError(() => validateNavigationUrl(raw), "invalid_binding");
    },
  );

  it("rejects embedded credentials", () => {
    expectProtocolError(() => validateNavigationUrl("https://user:pass@example.com/"), "invalid_binding");
  });
});

describe("tool dispatch", () => {
  it("tabs_context only lists managed tabs", async () => {
    const platform = createFakePlatform();
    platform.tabs.set("99", tabIdentity({ tab_id: "99", url: "https://private.example/secret", origin: "https://private.example" }));
    const result = okObject(await dispatch(platform, "tabs_context", {}, { managedTabIds: ["12"] }));
    const tabs = result.tabs as JsonObject[];
    expect(tabs).toHaveLength(1);
    expect(tabs[0]).toMatchObject({
      tab_id: "12",
      frame_id: "0",
      document_id: "doc-1",
      origin: "https://example.com",
      url: "https://example.com/page",
      title: "Example",
      attachment: "akort_tab_group",
    });
  });

  it("tabs_create places the new tab in the Akort group immediately", async () => {
    const platform = createFakePlatform();
    const result = okObject(await dispatch(platform, "tabs_create", {}));
    expect(platform.createdUrls).toEqual(["about:blank"]);
    expect(platform.groupedTabs).toEqual(["20"]);
    expect(result.tab_id).toBe("20");
    expect(result.group_id).toBe("group-20");
    expect(result.native_group_supported).toBe(true);
  });

  it("tabs_create validates an explicit url and rejects javascript:", async () => {
    const platform = createFakePlatform();
    const result = okObject(await dispatch(platform, "tabs_create", { url: "https://new.example/start" }));
    expect(platform.createdUrls).toEqual(["https://new.example/start"]);
    expect(platform.groupedTabs).toEqual(["20"]);
    expect(result.origin).toBe("https://new.example");
    await expectProtocolErrorAsync(() => dispatch(platform, "tabs_create", { url: "javascript:alert(1)" }), "invalid_binding");
    expect(platform.createdUrls).toHaveLength(1);
  });

  it("navigate validates urls, rejects unsafe schemes and pauses on unapproved external origins", async () => {
    const platform = createFakePlatform();
    await expectProtocolErrorAsync(() => dispatch(platform, "navigate", { url: "javascript:alert(1)" }), "invalid_binding");
    await expectProtocolErrorAsync(() => dispatch(platform, "navigate", { url: "file:///tmp/x" }), "invalid_binding");
    await expectProtocolErrorAsync(() => dispatch(platform, "navigate", { url: "chrome://settings" }), "invalid_binding");

    const pending = await dispatch(platform, "navigate", { url: "https://external.example/page" }, {
      binding: { ...binding, external_origin_approval: "pending" },
    });
    expect(pending.outcome).toBe("approval_request");
    if (pending.outcome === "approval_request") {
      expect(pending.approval_request).toMatchObject({
        kind: "browser_origin_approval",
        target_origin: "https://external.example",
        tool: "navigate",
        binding_id: "b1",
      });
    }
    expect(platform.navigated).toHaveLength(0);

    const denied = await expectProtocolErrorAsync(
      () => dispatch(platform, "navigate", { url: "https://external.example/page" }, {
        binding: { ...binding, external_origin_approval: "denied" },
      }),
      "approval_denied",
    );
    expect(denied.binding?.binding_id).toBe("b1");

    const approved = okObject(
      await dispatch(platform, "navigate", { url: "https://external.example/page" }, {
        binding: { ...binding, external_origin_approval: "approved" },
      }),
    );
    expect(platform.navigated).toEqual([{ tabId: "12", url: "https://external.example/page" }]);
    expect(approved.origin).toBe("https://external.example");

    const internal = okObject(await dispatch(platform, "navigate", { url: "https://example.com/next" }));
    expect(internal.origin).toBe("https://example.com");
    expect(platform.navigated).toHaveLength(2);
  });

  it("resize_window validates bounds and calls the platform", async () => {
    const platform = createFakePlatform();
    await expectProtocolErrorAsync(() => dispatch(platform, "resize_window", { width: 100, height: 500 }), "bad_json");
    await expectProtocolErrorAsync(() => dispatch(platform, "resize_window", { width: 9000, height: 500 }), "bad_json");
    await expectProtocolErrorAsync(() => dispatch(platform, "resize_window", { width: 1280, height: 100 }), "bad_json");
    await expectProtocolErrorAsync(() => dispatch(platform, "resize_window", { width: 1280.5, height: 800 }), "bad_json");
    const result = okObject(await dispatch(platform, "resize_window", { width: 1280, height: 800 }));
    expect(platform.resized).toEqual([{ tabId: "12", width: 1280, height: 800 }]);
    expect(result).toMatchObject({ width: 1280, height: 800 });
  });

  it.each(["read_page", "find", "get_page_text", "computer", "form_input", "upload_image"] as const)(
    "dispatches content tool %s with identity-bound request",
    async (tool) => {
      const platform = createFakePlatform();
      const args: JsonObject = { arg: "value" };
      const result = okObject(await dispatch(platform, tool, args));
      expect(result).toMatchObject({ ok: true, tool });
      expect(platform.contentMessages).toHaveLength(1);
      const sent = platform.contentMessages[0];
      expect(sent?.tabId).toBe("12");
      expect(sent?.frameId).toBe("0");
      expect(sent?.message).toEqual({
        type: "TOOL_EXEC",
        call_id: "call-1",
        tool,
        arguments: args,
        binding,
      });
    },
  );

  it("throws identity_mismatch when content replies come from another document, origin or call", async () => {
    const mismatches: Array<Record<string, unknown>> = [
      { document_id: "doc-old", origin: "https://example.com" },
      { document_id: "doc-1", origin: "https://evil.example" },
    ];
    for (const mismatch of mismatches) {
      const platform = createFakePlatform();
      platform.contentHandler = (message) => {
        const req = message as ContentToolRequest;
        if (req.type !== "TOOL_EXEC") throw new Error("bad message");
        return {
          type: "TOOL_RESULT",
          call_id: req.call_id,
          result: { value: 1 },
          ...mismatch,
        };
      };
      await expectProtocolErrorAsync(() => dispatch(platform, "read_page", {}), "identity_mismatch");
    }

    const platform = createFakePlatform();
    platform.contentHandler = () => ({
      type: "TOOL_RESULT",
      call_id: "other-call",
      result: { value: 1 },
      document_id: "doc-1",
      origin: "https://example.com",
    });
    await expectProtocolErrorAsync(() => dispatch(platform, "read_page", {}), "identity_mismatch");
  });

  it("propagates TOOL_ERROR with its code and binding", async () => {
    const platform = createFakePlatform();
    platform.contentHandler = (message) => {
      const req = message as ContentToolRequest;
      if (req.type !== "TOOL_EXEC") throw new Error("bad message");
      return {
        type: "TOOL_ERROR",
        call_id: req.call_id,
        code: "tool_unavailable",
        message: "element not found",
        document_id: "doc-1",
        origin: "https://example.com",
      };
    };
    const error = await expectProtocolErrorAsync(() => dispatch(platform, "find", { query: "x" }), "tool_unavailable");
    expect(error.message).toBe("element not found");
    expect(error.binding).toEqual(binding);
  });

  it("screenshot returns metadata and rejects oversized frames", async () => {
    const platform = createFakePlatform();
    const result = okObject(await dispatch(platform, "screenshot", {}));
    expect(result).toMatchObject({ mime_type: "image/png", data_base64: "aGVsbG8=", width: 100, height: 80 });
    expect(platform.screenshotCalls).toBe(1);

    platform.screenshotFactory = () => ({ mime_type: "image/png", data_base64: "A".repeat(900_001) });
    await expectProtocolErrorAsync(() => dispatch(platform, "screenshot", {}), "frame_too_large");
    expect(MAX_FRAME_BYTES).toBeGreaterThan(900_000);
  });

  it("javascript_tool checks bounds, origin approval and executes scripts", async () => {
    const platform = createFakePlatform();
    await expectProtocolErrorAsync(() => dispatch(platform, "javascript_tool", {}), "bad_json");
    await expectProtocolErrorAsync(
      () => dispatch(platform, "javascript_tool", { code: "A".repeat(65_537) }),
      "bad_json",
    );

    const external = await dispatch(platform, "javascript_tool", {
      code: "return 1",
      target_origin: "https://external.example",
    }, { binding: { ...binding, external_origin_approval: "pending" } });
    expect(external.outcome).toBe("approval_request");
    if (external.outcome === "approval_request") {
      expect(external.approval_request).toMatchObject({
        kind: "browser_origin_approval",
        target_origin: "https://external.example",
        tool: "javascript_tool",
        binding_id: "b1",
      });
    }
    expect(platform.scripts).toHaveLength(0);

    await expectProtocolErrorAsync(
      () => dispatch(platform, "javascript_tool", { code: "return 1", target_origin: "https://external.example" }, {
        binding: { ...binding, external_origin_approval: "denied" },
      }),
      "approval_denied",
    );

    const result = okObject(
      await dispatch(platform, "javascript_tool", { code: "return 42" }, {
        binding: { ...binding, external_origin_approval: "approved" },
      }),
    );
    expect(result).toEqual({ result: { value: 42 } });
    expect(platform.scripts).toHaveLength(1);
    expect(platform.scripts[0]).toMatchObject({
      tabId: "12",
      frameId: "0",
      documentId: "doc-1",
      code: "return 42",
    });
  });

  it("read_console_messages only returns entries from the bound document and origin", async () => {
    const platform = createFakePlatform();
    platform.consoleEntries = [
      consoleEntry({ text: "mine" }),
      consoleEntry({ text: "old-document", document_id: "doc-0" }),
      consoleEntry({ text: "other-origin", origin: "https://other.example" }),
    ];
    const result = okObject(await dispatch(platform, "read_console_messages", {}));
    const messages = result.messages as JsonObject[];
    expect(messages).toHaveLength(1);
    expect(messages[0]?.text).toBe("mine");
  });

  it("read_network_requests filters by document/origin and redacts sensitive data by default", async () => {
    const platform = createFakePlatform();
    platform.networkEntries = [
      networkEntry(),
      networkEntry({ request_id: "req-old", document_id: "doc-0" }),
      networkEntry({ request_id: "req-other", origin: "https://other.example" }),
    ];
    const result = okObject(await dispatch(platform, "read_network_requests", {}));
    const requests = result.requests as JsonObject[];
    expect(requests).toHaveLength(1);
    expect(requests[0]?.request_id).toBe("req-1");
    expect((requests[0]?.request_headers as JsonObject).Authorization).toBe(REDACTED_VALUE);
    expect(String(requests[0]?.url)).not.toContain("abc123");

    const raw = okObject(await dispatch(platform, "read_network_requests", { include_sensitive: true }));
    const rawRequests = raw.requests as JsonObject[];
    expect((rawRequests[0]?.request_headers as JsonObject).Authorization).toBe("Bearer super-secret");
  });

  it("clip_capture and gif_capture capture bounded frames with a byte cap", async () => {
    const platform = createFakePlatform();
    const clip = okObject(await dispatch(platform, "clip_capture", {}));
    expect(platform.screenshotCalls).toBe(1);
    expect(clip.frame_count).toBe(1);

    await expectProtocolErrorAsync(() => dispatch(platform, "gif_capture", { max_frames: 31 }), "bad_json");
    await expectProtocolErrorAsync(() => dispatch(platform, "gif_capture", { interval_ms: 50 }), "bad_json");
    await expectProtocolErrorAsync(() => dispatch(platform, "gif_capture", { duration_ms: 15_001 }), "bad_json");

    platform.screenshotCalls = 0;
    const gif = okObject(
      await dispatch(platform, "gif_capture", { max_frames: 3, interval_ms: 100, duration_ms: 300 }),
    );
    expect(platform.screenshotCalls).toBe(3);
    expect(gif.frame_count).toBe(3);
    expect((gif.frames as JsonObject[]).length).toBe(3);

    platform.screenshotFactory = () => ({ mime_type: "image/png", data_base64: "B".repeat(400_000) });
    await expectProtocolErrorAsync(
      () => dispatch(platform, "gif_capture", { max_frames: 3, interval_ms: 100, duration_ms: 300 }),
      "frame_too_large",
    );
  });

  it("aborts clip and gif capture immediately when stopped", async () => {
    const platform = createFakePlatform();
    const preAborted = new AbortController();
    preAborted.abort();
    await expectProtocolErrorAsync(() => dispatch(platform, "gif_capture", {}, { signal: preAborted.signal }), "stopped");
    expect(platform.screenshotCalls).toBe(0);

    const mid = new AbortController();
    platform.screenshotFactory = () => {
      mid.abort();
      return { mime_type: "image/png", data_base64: "aGVsbG8=" };
    };
    await expectProtocolErrorAsync(
      () => dispatch(platform, "gif_capture", { max_frames: 3, interval_ms: 100, duration_ms: 300 }, { signal: mid.signal }),
      "stopped",
    );
    expect(platform.screenshotCalls).toBe(1);
  });

  it("checks signal aborted around platform calls", async () => {
    const platform = createFakePlatform();
    const controller = new AbortController();
    platform.getConsoleMessages = async () => {
      controller.abort();
      return [consoleEntry()];
    };
    await expectProtocolErrorAsync(
      () => dispatch(platform, "read_console_messages", {}, { signal: controller.signal }),
      "stopped",
    );
  });

  it("dispatches all 16 tools without an unknown-tool path", async () => {
    const platform = createFakePlatform();
    platform.networkEntries = [networkEntry()];
    platform.consoleEntries = [consoleEntry()];
    const argsByTool: Record<BrowserTool, JsonObject> = {
      tabs_context: {},
      tabs_create: {},
      navigate: { url: "https://example.com/page" },
      resize_window: { width: 800, height: 600 },
      read_page: {},
      find: {},
      get_page_text: {},
      screenshot: {},
      computer: {},
      form_input: {},
      javascript_tool: { code: "return 1" },
      upload_image: {},
      read_console_messages: {},
      read_network_requests: {},
      clip_capture: {},
      gif_capture: { max_frames: 1, interval_ms: 100, duration_ms: 100 },
    };
    expect(Object.keys(argsByTool).sort()).toEqual([...BROWSER_TOOLS].sort());
    const dispatcher = new ToolDispatcher(createDeps(platform, ["12", "20"]));
    for (const tool of BROWSER_TOOLS) {
      const result = await dispatcher.dispatch(
        { call_id: `call-${tool}`, tool, arguments: argsByTool[tool], binding },
        new AbortController().signal,
      );
      expect(result.outcome).toBe("ok");
    }
  });
});

describe("StopBannerController", () => {
  afterEach(() => {
    document.documentElement.innerHTML = "";
  });

  function openController(): StopBannerController {
    return new StopBannerController({ shadowMode: "open" });
  }

  function hostElement(): HTMLElement | null {
    return document.querySelector<HTMLElement>("[data-akort-banner]");
  }

  it("mounts a fixed amber banner with a Stop button inside a closed shadow root by default", () => {
    const controller = new StopBannerController();
    controller.mount(binding, () => {});
    const host = hostElement();
    expect(host).not.toBeNull();
    expect(host?.getAttribute("data-akort-banner")).toBe("active");
    expect(host?.shadowRoot).toBeNull();
    expect(controller.isMounted()).toBe(true);
    expect(controller.getState()).toBe("active");
    controller.unmount();
  });

  it("renders amber accent, label, and XSS-safe actor/mission text in its shadow DOM", () => {
    const controller = openController();
    const xssBinding = { ...binding, actor_id: "<img src=x onerror=alert(1)>", mission_id: "<script>alert(1)</script>" };
    controller.mount(xssBinding, () => {});
    const host = hostElement();
    expect(host).not.toBeNull();
    const shadow = host?.shadowRoot;
    expect(shadow).not.toBeNull();
    expect(shadow?.innerHTML).toContain("#E5A93B");
    expect(shadow?.innerHTML).not.toMatch(/https?:\/\//);
    expect(shadow?.querySelector("img")).toBeNull();
    expect(shadow?.querySelector("script")).toBeNull();
    const text = shadow?.textContent ?? "";
    expect(text).toContain("Akort");
    expect(text).toContain("<img src=x onerror=alert(1)>");
    expect(text).toContain("<script>alert(1)</script>");
    const button = shadow?.querySelector<HTMLButtonElement>('button[data-akort-stop="true"]');
    expect(button).not.toBeNull();
    expect(button?.textContent).toBe("Stop");
    expect(button?.getAttribute("aria-label")).toBe("Stop Akort agent access");
    controller.unmount();
  });

  it("fires onStop synchronously once on Stop click and marks the banner stopped", () => {
    const controller = openController();
    const stopped: BindingIdentity[] = [];
    controller.mount(binding, (stoppedBinding) => stopped.push(stoppedBinding));
    const shadow = hostElement()?.shadowRoot;
    const button = shadow?.querySelector<HTMLButtonElement>('button[data-akort-stop="true"]');
    expect(button).not.toBeNull();
    button?.click();
    expect(stopped).toEqual([binding]);
    expect(controller.getState()).toBe("stopped");
    expect(hostElement()?.getAttribute("data-akort-banner")).toBe("stopped");
    expect(button?.disabled).toBe(true);
    button?.click();
    expect(stopped).toHaveLength(1);
    controller.unmount();
  });

  it("updates actor/mission display without re-enabling a stopped banner", () => {
    const controller = openController();
    const stopped: BindingIdentity[] = [];
    controller.mount(binding, (b) => stopped.push(b));
    const updated = { ...binding, actor_id: "actor-2", mission_id: "mission-2" };
    controller.update(updated);
    expect(hostElement()?.shadowRoot?.textContent).toContain("actor-2");
    expect(hostElement()?.shadowRoot?.textContent).toContain("mission-2");
    const button = hostElement()?.shadowRoot?.querySelector<HTMLButtonElement>('button[data-akort-stop="true"]');
    button?.click();
    expect(stopped).toHaveLength(1);
    expect(stopped[0]).toEqual(updated);
    controller.update({ ...updated, actor_id: "actor-3" });
    expect(controller.getState()).toBe("stopped");
    expect(button?.disabled).toBe(true);
    controller.unmount();
  });

  it("markStopped updates state without invoking onStop", () => {
    const controller = openController();
    const stopped: BindingIdentity[] = [];
    controller.mount(binding, (b) => stopped.push(b));
    controller.markStopped();
    expect(stopped).toEqual([]);
    expect(controller.getState()).toBe("stopped");
    expect(hostElement()?.getAttribute("data-akort-banner")).toBe("stopped");
    controller.unmount();
  });

  it("re-inserts the host via MutationObserver if page script removes it while active", async () => {
    const controller = openController();
    controller.mount(binding, () => {});
    const host = hostElement();
    expect(host).not.toBeNull();
    host?.remove();
    expect(hostElement()).toBeNull();
    await Promise.resolve();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(hostElement()).not.toBeNull();
    expect(controller.isMounted()).toBe(true);
    controller.unmount();
  });

  it("unmount removes the host cleanly and stops observing", async () => {
    const controller = openController();
    controller.mount(binding, () => {});
    controller.unmount();
    expect(hostElement()).toBeNull();
    expect(controller.isMounted()).toBe(false);
    expect(controller.getState()).toBe("idle");
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(hostElement()).toBeNull();
  });
});

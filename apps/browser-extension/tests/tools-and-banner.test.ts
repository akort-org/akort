// SPDX-License-Identifier: AGPL-3.0-only
// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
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
import {
  ChromePlatformAdapter,
  runPageSource as chromeRunPageSource,
  type ChromeApi,
  type ChromeWebRequestDetails,
} from "../src/shells/chrome/adapter";
import {
  FirefoxPlatformAdapter,
  runPageSource as firefoxRunPageSource,
  type FirefoxApi,
  type FirefoxWebRequestDetails,
} from "../src/shells/firefox/adapter";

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

async function drainMicrotasks(turns = 10): Promise<void> {
  for (let index = 0; index < turns; index += 1) await Promise.resolve();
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
  resized: Array<{ tabId: string; width: number; height: number; signal: AbortSignal | undefined }>;
  closedTabs: string[];
  managedTabSets: string[][];
  contentMessages: Array<{ tabId: string; frameId: string; message: unknown; signal: AbortSignal }>;
  scripts: Array<{ tabId: string; frameId: string; documentId: string; code: string; signal: AbortSignal }>;
  screenshotCalls: number;
  screenshotSignals: Array<AbortSignal | undefined>;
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
    closedTabs: [],
    managedTabSets: [],
    contentMessages: [],
    scripts: [],
    screenshotCalls: 0,
    screenshotSignals: [],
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
    getActiveTab: async () => tabs.get(binding.tab_id) ?? null,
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
    closeTab: async (tabId) => {
      platform.closedTabs.push(tabId);
      tabs.delete(tabId);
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
    resizeWindow: async (tabId, width, height, signal) => {
      platform.resized.push({ tabId, width, height, signal });
      return { width, height };
    },
    captureScreenshot: async (_tabId, _options, signal) => {
      platform.screenshotCalls += 1;
      platform.screenshotSignals.push(signal);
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
    setManagedTabs: (tabIds) => {
      platform.managedTabSets.push([...tabIds].sort());
    },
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
  options: {
    binding?: BindingIdentity;
    signal?: AbortSignal;
    managedTabIds?: string[];
    approvedOrigins?: ReadonlySet<string>;
  } = {},
): Promise<ToolDispatchResult> {
  const useBinding = options.binding ?? binding;
  const req = {
    call_id: "call-1",
    tool,
    arguments: args,
    binding: useBinding,
    ...(options.approvedOrigins ? { approvedOrigins: options.approvedOrigins } : {}),
  };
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

  it("redacts F364 headers (www-authenticate, x-session-id, Bearer-valued custom headers) and query params", () => {
    const entry = networkEntry({
      url: "https://example.com/cb?id_token=id1&refresh_token=rt1&client_secret=cs1&jwt=j1&page=2",
      request_headers: {
        Accept: "application/json",
        "X-Session-Id": "sess-123",
        "X-Trace": "Bearer trace-secret",
        "X-Plain": "visible",
      },
      response_headers: {
        "WWW-Authenticate": 'Bearer realm="api"',
        "Content-Type": "application/json",
      },
    });
    const [redacted] = redactNetworkRequests([entry]);
    const out = redacted as JsonObject;
    const url = String(out.url);
    for (const param of ["id_token", "refresh_token", "client_secret", "jwt"]) {
      expect(url).toContain(`${param}=${encodeURIComponent(REDACTED_VALUE)}`);
    }
    expect(url).toContain("page=2");
    expect(url).not.toContain("id1");
    expect(url).not.toContain("rt1");
    expect(url).not.toContain("cs1");
    expect(url).not.toContain("j1");
    const reqHeaders = out.request_headers as JsonObject;
    expect(reqHeaders["X-Session-Id"]).toBe(REDACTED_VALUE);
    expect(reqHeaders["X-Trace"]).toBe(REDACTED_VALUE);
    expect(reqHeaders["X-Plain"]).toBe("visible");
    const resHeaders = out.response_headers as JsonObject;
    expect(resHeaders["WWW-Authenticate"]).toBe(REDACTED_VALUE);
    expect(resHeaders["Content-Type"]).toBe("application/json");
  });

  it("redacts credentials and sensitive query params inside referer, referrer and location headers (F364)", () => {
    const entry = networkEntry({
      request_headers: {
        Referer: "https://user:pass@example.com/page?page=2&token=tok-r&api_key=key-r",
        Referrer: "https://example.com/next?session=sess-ref&q=ok",
      },
      response_headers: {
        Location: "https://example.com/landing?code=auth-code&id_token=id-1&page=3",
        "Content-Type": "text/html",
      },
    });
    const [redacted] = redactNetworkRequests([entry]);
    const headers = (redacted as JsonObject);
    const reqHeaders = headers.request_headers as JsonObject;
    const referer = String(reqHeaders.Referer);
    expect(referer).toContain("page=2");
    expect(referer).toContain(`token=${encodeURIComponent(REDACTED_VALUE)}`);
    expect(referer).toContain(`api_key=${encodeURIComponent(REDACTED_VALUE)}`);
    expect(referer).not.toContain("user");
    expect(referer).not.toContain("pass");
    expect(referer).not.toContain("tok-r");
    expect(referer).not.toContain("key-r");
    const referrer = String(reqHeaders.Referrer);
    expect(referrer).toContain("q=ok");
    expect(referrer).toContain(`session=${encodeURIComponent(REDACTED_VALUE)}`);
    expect(referrer).not.toContain("sess-ref");
    const resHeaders = headers.response_headers as JsonObject;
    const location = String(resHeaders.Location);
    expect(location).toContain("page=3");
    expect(location).toContain(`code=${encodeURIComponent(REDACTED_VALUE)}`);
    expect(location).toContain(`id_token=${encodeURIComponent(REDACTED_VALUE)}`);
    expect(location).not.toContain("auth-code");
    expect(location).not.toContain("id-1");
    expect(resHeaders["Content-Type"]).toBe("text/html");

    const [raw] = redactNetworkRequests([entry], true);
    const rawHeaders = (raw as JsonObject).request_headers as JsonObject;
    expect(String(rawHeaders.Referer)).toContain("tok-r");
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

  it("tabs_create accepts an explicit about:blank url alongside an omitted url", async () => {
    const omitted = createFakePlatform();
    const omittedResult = okObject(await dispatch(omitted, "tabs_create", {}));
    expect(omitted.createdUrls).toEqual(["about:blank"]);
    expect(omitted.navigated).toEqual([]);
    expect(omitted.groupedTabs).toEqual([String(omittedResult.tab_id)]);
    expect(omittedResult.url).toBe("about:blank");

    const explicit = createFakePlatform();
    const explicitResult = okObject(await dispatch(explicit, "tabs_create", { url: "about:blank" }));
    expect(explicit.createdUrls).toEqual(["about:blank"]);
    expect(explicit.navigated).toEqual([]);
    expect(explicit.groupedTabs).toEqual([String(explicitResult.tab_id)]);
    expect(explicitResult.url).toBe("about:blank");
    expect(explicitResult).toEqual(omittedResult);
  });

  it("tabs_create validates an explicit url and rejects javascript:", async () => {
    const platform = createFakePlatform();
    const result = okObject(await dispatch(platform, "tabs_create", { url: "https://new.example/start" }, {
      approvedOrigins: new Set(["https://example.com", "https://new.example"]),
    }));
    expect(platform.createdUrls).toEqual(["about:blank"]);
    expect(platform.groupedTabs).toEqual(["20"]);
    expect(platform.navigated).toEqual([{ tabId: "20", url: "https://new.example/start" }]);
    expect(result.origin).toBe("https://new.example");
    await expectProtocolErrorAsync(() => dispatch(platform, "tabs_create", { url: "javascript:alert(1)" }), "invalid_binding");
    expect(platform.createdUrls).toHaveLength(1);
  });

  it("tabs_create groups the blank tab before navigating and closes it on failure", async () => {
    const platform = createFakePlatform();
    const order: string[] = [];
    const originalEnsure = platform.ensureAkortTabGroup.bind(platform);
    platform.ensureAkortTabGroup = async (tabId) => {
      order.push(`group:${tabId}`);
      return originalEnsure(tabId);
    };
    const originalNavigate = platform.navigateTab.bind(platform);
    platform.navigateTab = async (tabId, url, signal) => {
      order.push(`navigate:${tabId}:${url}`);
      return originalNavigate(tabId, url, signal);
    };
    await dispatch(platform, "tabs_create", { url: "https://new.example/start" }, {
      approvedOrigins: new Set(["https://new.example"]),
    });
    expect(order).toEqual(["group:20", "navigate:20:https://new.example/start"]);

    // grouping failure closes the created tab
    const groupFail = createFakePlatform();
    groupFail.ensureAkortTabGroup = async () => {
      throw new ProtocolError("tool_unavailable", "no native groups");
    };
    await expectProtocolErrorAsync(() => dispatch(groupFail, "tabs_create", {}), "tool_unavailable");
    expect(groupFail.createdUrls).toEqual(["about:blank"]);
    expect(groupFail.closedTabs).toEqual(["20"]);

    // abort after grouping closes the created tab
    const aborted = createFakePlatform();
    const controller = new AbortController();
    aborted.ensureAkortTabGroup = async (tabId) => {
      controller.abort();
      return { groupId: `group-${tabId}`, nativeGroupSupported: true };
    };
    await expectProtocolErrorAsync(
      () => dispatch(aborted, "tabs_create", {}, { signal: controller.signal }),
      "stopped",
    );
    expect(aborted.closedTabs).toEqual(["20"]);

    // redirect failure closes the created tab
    const redirectFail = createFakePlatform();
    redirectFail.navigateTab = async (tabId, url) => {
      redirectFail.navigated.push({ tabId, url });
      const next = tabIdentity({
        tab_id: tabId,
        document_id: "doc-redir",
        origin: "https://evil.example",
        url: "https://evil.example/landing",
      });
      return next;
    };
    await expectProtocolErrorAsync(
      () => dispatch(redirectFail, "tabs_create", { url: "https://new.example/start" }, {
        approvedOrigins: new Set(["https://new.example"]),
      }),
      "approval_denied",
    );
    expect(redirectFail.closedTabs).toEqual(["20"]);
  });

  it("navigate validates urls, rejects unsafe schemes and fails closed on unapproved external origins", async () => {
    const platform = createFakePlatform();
    await expectProtocolErrorAsync(() => dispatch(platform, "navigate", { url: "javascript:alert(1)" }), "invalid_binding");
    await expectProtocolErrorAsync(() => dispatch(platform, "navigate", { url: "file:///tmp/x" }), "invalid_binding");
    await expectProtocolErrorAsync(() => dispatch(platform, "navigate", { url: "chrome://settings" }), "invalid_binding");

    const pending = await expectProtocolErrorAsync(
      () => dispatch(platform, "navigate", { url: "https://external.example/page" }, {
        binding: { ...binding, external_origin_approval: "pending" },
      }),
      "approval_denied",
    );
    expect(pending.binding?.binding_id).toBe("b1");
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
        approvedOrigins: new Set(["https://example.com", "https://external.example"]),
      }),
    );
    expect(platform.navigated).toEqual([{ tabId: "12", url: "https://external.example/page" }]);
    expect(approved.origin).toBe("https://external.example");

    const internal = okObject(await dispatch(platform, "navigate", { url: "https://example.com/next" }));
    expect(internal.origin).toBe("https://example.com");
    expect(platform.navigated).toHaveLength(2);
  });

  it("navigate rejects post-redirect to an unapproved origin", async () => {
    const platform = createFakePlatform();
    platform.navigateTab = async (tabId, url) => {
      platform.navigated.push({ tabId, url });
      return tabIdentity({
        tab_id: tabId,
        document_id: "doc-redirect",
        origin: "https://evil.example",
        url: "https://evil.example/lp",
      });
    };
    await expectProtocolErrorAsync(
      () => dispatch(platform, "navigate", { url: "https://example.com/start" }),
      "approval_denied",
    );
    expect(platform.navigated).toHaveLength(1);
  });

  it("rejects subframe bindings for top-frame-only tools", async () => {
    const platform = createFakePlatform();
    const subframe = { ...binding, frame_id: "7" };
    await expectProtocolErrorAsync(
      () => dispatch(platform, "navigate", { url: "https://example.com/x" }, { binding: subframe }),
      "approval_denied",
    );
    await expectProtocolErrorAsync(() => dispatch(platform, "screenshot", {}, { binding: subframe }), "approval_denied");
    await expectProtocolErrorAsync(() => dispatch(platform, "clip_capture", {}, { binding: subframe }), "approval_denied");
    await expectProtocolErrorAsync(() => dispatch(platform, "gif_capture", {}, { binding: subframe }), "approval_denied");
    expect(platform.navigated).toHaveLength(0);
    expect(platform.screenshotCalls).toBe(0);
  });

  it("resize_window validates bounds and calls the platform", async () => {
    const platform = createFakePlatform();
    await expectProtocolErrorAsync(() => dispatch(platform, "resize_window", { width: 100, height: 500 }), "bad_json");
    await expectProtocolErrorAsync(() => dispatch(platform, "resize_window", { width: 9000, height: 500 }), "bad_json");
    await expectProtocolErrorAsync(() => dispatch(platform, "resize_window", { width: 1280, height: 100 }), "bad_json");
    await expectProtocolErrorAsync(() => dispatch(platform, "resize_window", { width: 1280.5, height: 800 }), "bad_json");
    const result = okObject(await dispatch(platform, "resize_window", { width: 1280, height: 800 }));
    expect(platform.resized).toMatchObject([{ tabId: "12", width: 1280, height: 800 }]);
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

  it("throws identity_mismatch when content replies come from another document, origin, call or token", async () => {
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

    const tokenPlatform = createFakePlatform();
    tokenPlatform.contentHandler = (message) => {
      const req = message as ContentToolRequest;
      if (req.type !== "TOOL_EXEC") throw new Error("bad message");
      return {
        type: "TOOL_RESULT",
        call_id: req.call_id,
        result: { value: 1 },
        document_id: "doc-1",
        document_token: "stale-token",
        origin: "https://example.com",
      };
    };
    await expectProtocolErrorAsync(
      () => dispatchBrowserTool(
        createDeps(tokenPlatform),
        { call_id: "call-1", tool: "read_page", arguments: {}, binding, expectedDocumentToken: "expected-token" },
        new AbortController().signal,
      ),
      "identity_mismatch",
    );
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

    const external = await expectProtocolErrorAsync(
      () => dispatch(platform, "javascript_tool", {
        code: "return 1",
        target_origin: "https://external.example",
      }, { binding: { ...binding, external_origin_approval: "pending" } }),
      "approval_denied",
    );
    expect(external.binding?.binding_id).toBe("b1");
    expect(platform.scripts).toHaveLength(0);

    await expectProtocolErrorAsync(
      () => dispatch(platform, "javascript_tool", { code: "return 1", target_origin: "https://external.example" }, {
        binding: { ...binding, external_origin_approval: "denied" },
      }),
      "approval_denied",
    );

    const result = okObject(
      await dispatch(platform, "javascript_tool", { code: "return 42", target_origin: "https://external.example" }, {
        binding: { ...binding, external_origin_approval: "approved" },
        approvedOrigins: new Set(["https://example.com", "https://external.example"]),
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
      await dispatch(platform, "gif_capture", { max_frames: 3, interval_ms: 550, duration_ms: 1650 }),
    );
    expect(platform.screenshotCalls).toBe(3);
    expect(gif.frame_count).toBe(3);
    expect((gif.frames as JsonObject[]).length).toBe(3);

    platform.screenshotFactory = () => ({ mime_type: "image/png", data_base64: "B".repeat(400_000) });
    await expectProtocolErrorAsync(
      () => dispatch(platform, "gif_capture", { max_frames: 3, interval_ms: 550, duration_ms: 1650 }),
      "frame_too_large",
    );
  });

  it("enforces the minimum capture interval and defaults to 600ms", async () => {
    const platform = createFakePlatform();
    await expectProtocolErrorAsync(() => dispatch(platform, "clip_capture", { interval_ms: 549 }), "bad_json");
    await expectProtocolErrorAsync(() => dispatch(platform, "gif_capture", { interval_ms: 549 }), "bad_json");
    await expectProtocolErrorAsync(() => dispatch(platform, "gif_capture", { interval_ms: 550.5 }), "bad_json");

    // default interval is 600ms, so a 1200ms duration yields at most 2 frames
    const twoFrames = okObject(await dispatch(platform, "gif_capture", { max_frames: 5, duration_ms: 1200 }));
    expect(twoFrames.frame_count).toBe(2);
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
      () => dispatch(platform, "gif_capture", { max_frames: 3, interval_ms: 550, duration_ms: 1650 }, { signal: mid.signal }),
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
      gif_capture: { max_frames: 1, interval_ms: 550, duration_ms: 100 },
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
    await drainMicrotasks();
    expect(hostElement()).not.toBeNull();
    expect(controller.isMounted()).toBe(true);
    controller.unmount();
  });

  it("restores host visibility when page script tampers with style, hidden or class while active", async () => {
    const controller = openController();
    controller.mount(binding, () => {});
    const host = hostElement();
    expect(host).not.toBeNull();
    host!.style.display = "none";
    host!.hidden = true;
    host!.className = "page-class";
    host!.setAttribute("aria-hidden", "true");
    await drainMicrotasks();
    expect(host!.style.display).toBe("block");
    expect(host!.hidden).toBe(false);
    expect(host!.hasAttribute("class")).toBe(false);
    expect(host!.hasAttribute("aria-hidden")).toBe(false);
    controller.unmount();
  });

  it("unmount removes the host cleanly and stops observing", async () => {
    const controller = openController();
    controller.mount(binding, () => {});
    controller.unmount();
    expect(hostElement()).toBeNull();
    expect(controller.isMounted()).toBe(false);
    expect(controller.getState()).toBe("idle");
    await drainMicrotasks();
    expect(hostElement()).toBeNull();
  });

  it("re-attaches and re-observes the new root after document.replaceChild(newRoot, documentElement) (#5)", async () => {
    const controller = openController();
    controller.mount(binding, () => {});
    const replacement = document.createElement("html");
    const body = document.createElement("body");
    replacement.appendChild(body);
    document.replaceChild(replacement, document.documentElement);
    await drainMicrotasks();
    const host = hostElement();
    expect(host).not.toBeNull();
    expect(host?.parentNode).toBe(replacement);
    expect(controller.isMounted()).toBe(true);

    // The new root must be observed too: removing the host from it restores it again.
    host?.remove();
    expect(hostElement()).toBeNull();
    await drainMicrotasks();
    expect(hostElement()).not.toBeNull();
    expect(hostElement()?.parentNode).toBe(replacement);
    expect(controller.isMounted()).toBe(true);
    controller.unmount();
    expect(hostElement()).toBeNull();
  });

  it("isMounted returns false when the host is disconnected (#5)", () => {
    const controller = openController();
    controller.mount(binding, () => {});
    const host = hostElement();
    expect(controller.isMounted()).toBe(true);
    host?.remove();
    expect(controller.isMounted()).toBe(false);
    controller.unmount();
  });
});

function makeEvent<Args extends unknown[]>(cloneDelivery = false) {
  const listeners = new Set<(...args: Args) => void>();
  return {
    addListener: (listener: (...args: Args) => void) => {
      listeners.add(listener);
    },
    removeListener: (listener: (...args: Args) => void) => {
      listeners.delete(listener);
    },
    emit: (...args: Args) => {
      for (const listener of [...listeners]) listener(...(cloneDelivery ? structuredClone(args) : args));
    },
    get size() {
      return listeners.size;
    },
  };
}

interface FakeTab {
  id: number;
  windowId: number;
  url: string;
  pendingUrl?: string;
  title?: string;
  active?: boolean;
  groupId?: number;
}

interface ShellFakeOptions {
  kind: "chrome" | "firefox";
  onCapture?: () => void;
  onNavigate?: (tabId: number, url: string) => FakeTab;
  failGrouping?: boolean;
  onGroup?: (tabId: number) => void;
  onExecuteScript?: (injection: {
    target: { tabId: number; frameIds?: number[]; documentIds?: string[] };
    func?: unknown;
    args?: unknown[];
    world?: "ISOLATED" | "MAIN";
  }) => void;
  withCaptureTab?: boolean;
  holdFirstExecuteScript?: boolean;
  onQuery?: (queryInfo: { active?: boolean; windowId?: number; groupId?: number }) => void;
  cloneEventDetails?: boolean;
}

function createShellFake(options: ShellFakeOptions) {
  const tabs = new Map<number, FakeTab>();
  const created: Array<{ url?: string; active?: boolean }> = [];
  const closed: number[] = [];
  const grouped: number[] = [];
  const groupsTouched: Array<{ groupId: number; title?: string }> = [];
  const sentMessages: Array<{ tabId: number; message: unknown; options?: unknown }> = [];
  const scriptInjections: Array<{
    target: { tabId: number; frameIds?: number[]; documentIds?: string[] };
    func?: unknown;
    args?: unknown[];
    world?: "ISOLATED" | "MAIN";
  }> = [];
  const captureTabCalls: Array<{ tabId: number; options?: unknown }> = [];
  const captureVisibleTabCalls: number[] = [];
  let holdNextExecuteScript = options.holdFirstExecuteScript === true;
  let nextTabId = 100;
  let nextGroupId = 1;

  const tabsApi = {
    get: async (tabId: number) => tabs.get(tabId),
    query: async (queryInfo: { active?: boolean; windowId?: number; groupId?: number }) => {
      options.onQuery?.(queryInfo);
      let out = [...tabs.values()];
      if (queryInfo.groupId !== undefined) out = out.filter((t) => t.groupId === queryInfo.groupId);
      if (queryInfo.active) out = out.filter((t) => t.active === true);
      if (queryInfo.windowId !== undefined) out = out.filter((t) => t.windowId === queryInfo.windowId);
      if (queryInfo.active && out.length > 1) out = [out[0]!];
      return out;
    },
    create: async (props: { url?: string; active?: boolean }) => {
      const id = nextTabId++;
      created.push(props);
      const tab: FakeTab = { id, windowId: 1, url: props.url ?? "", title: "New Tab", active: props.active ?? false };
      tabs.set(id, tab);
      return tab;
    },
    update: async (tabId: number, props: { url?: string; active?: boolean }) => {
      const tab = tabs.get(tabId);
      if (!tab) throw new Error("missing tab");
      if (props.active === true) {
        for (const other of tabs.values()) if (other.windowId === tab.windowId) other.active = other.id === tabId;
        tab.active = true;
      }
      if (props.url !== undefined) {
        const next = options.onNavigate ? options.onNavigate(tabId, props.url) : { ...tab, url: props.url };
        tabs.set(tabId, next);
        return next;
      }
      return tab;
    },
    remove: async (tabId: number) => {
      closed.push(tabId);
      tabs.delete(tabId);
    },
    group: async (groupOptions: { tabIds: number | number[]; groupId?: number }) => {
      if (options.failGrouping) throw new Error("group failed");
      const ids = Array.isArray(groupOptions.tabIds) ? groupOptions.tabIds : [groupOptions.tabIds];
      const groupId = groupOptions.groupId ?? nextGroupId++;
      for (const id of ids) {
        const tab = tabs.get(id);
        if (tab) tab.groupId = groupId;
        grouped.push(id);
        options.onGroup?.(id);
      }
      return groupId;
    },
    sendMessage: async (tabId: number, message: unknown, msgOptions?: unknown) => {
      sentMessages.push({ tabId, message, options: msgOptions });
      return undefined;
    },
    captureVisibleTab: async (windowId?: number | null) => {
      captureVisibleTabCalls.push(windowId ?? -1);
      options.onCapture?.();
      return "data:image/png;base64,aGVsbG8=";
    },
    ...(options.withCaptureTab
      ? {
          captureTab: async (tabId: number, captureOptions?: unknown) => {
            captureTabCalls.push({ tabId, options: captureOptions });
            options.onCapture?.();
            return "data:image/png;base64,aGVsbG8=";
          },
        }
      : {}),
    onRemoved: makeEvent<[number, unknown]>(),
    onUpdated: makeEvent<[number, { url?: string; groupId?: number }]>(),
    onActivated: makeEvent<[{ tabId: number; windowId: number }]>(),
  };

  const tabGroupsApi = {
    get: async (groupId: number) => {
      const found = groupsTouched.find((g) => g.groupId === groupId);
      return found ? { id: groupId, title: found.title, color: "yellow", windowId: 1 } : undefined;
    },
    query: async () => [],
    update: async (groupId: number, props: { title?: string; color?: string }) => {
      const existing = groupsTouched.find((g) => g.groupId === groupId);
      if (existing) Object.assign(existing, props);
      else groupsTouched.push({ groupId, ...props });
      return { id: groupId, ...props };
    },
    onUpdated: makeEvent<[{ id: number; title?: string }]>(),
    onRemoved: makeEvent<[{ id: number; title?: string }]>(),
  };

  type FakeNavigationDetails = {
    tabId: number;
    frameId: number;
    url: string;
    documentId?: string;
    error?: string;
    timeStamp?: number;
  };
  const clone = options.cloneEventDetails === true;
  const webNavigation = {
    onBeforeNavigate: makeEvent<[FakeNavigationDetails]>(clone),
    onCommitted: makeEvent<[FakeNavigationDetails]>(clone),
    onCompleted: makeEvent<[FakeNavigationDetails]>(clone),
    onHistoryStateUpdated: makeEvent<[FakeNavigationDetails]>(clone),
    onReferenceFragmentUpdated: makeEvent<[FakeNavigationDetails]>(clone),
    onErrorOccurred: makeEvent<[FakeNavigationDetails]>(clone),
  };

  const webRequest = {
    onSendHeaders: makeEvent<[ChromeWebRequestDetails | FirefoxWebRequestDetails]>(clone),
    onHeadersReceived: makeEvent<[ChromeWebRequestDetails | FirefoxWebRequestDetails]>(clone),
    onCompleted: makeEvent<[ChromeWebRequestDetails | FirefoxWebRequestDetails]>(clone),
    onErrorOccurred: makeEvent<[ChromeWebRequestDetails | FirefoxWebRequestDetails]>(clone),
    onBeforeRedirect: makeEvent<[ChromeWebRequestDetails | FirefoxWebRequestDetails]>(clone),
  };

  type Injection = {
    target: { tabId: number; frameIds?: number[]; documentIds?: string[] };
    func?: unknown;
    args?: unknown[];
    world?: "ISOLATED" | "MAIN";
  };
  type InjectionResult = { result?: unknown; frameId?: number; documentId?: string; error?: unknown };
  const scripting = {
    executeScript: async (injection: Injection): Promise<InjectionResult[]> => {
      scriptInjections.push(injection);
      options.onExecuteScript?.(injection);
      if (holdNextExecuteScript) {
        holdNextExecuteScript = false;
        return new Promise<never>(() => undefined);
      }
      return [{ result: { ran: true }, frameId: 0, documentId: injection.target.documentIds?.[0] }];
    },
  };

  const runtime = {
    getManifest: () => ({ version: "0.1.0" }),
    id: options.kind === "chrome" ? "chrome-ext-id" : "browser-extension@akort.dev",
    getURL: (path: string) =>
      options.kind === "chrome"
        ? `chrome-extension://chrome-ext-id/${path}`
        : `moz-extension://11111111-2222-3333-4444-555555555555/${path}`,
    connectNative: () => {
      const msg = makeEvent<[unknown]>();
      const disc = makeEvent<[unknown]>();
      return { postMessage: () => {}, disconnect: () => {}, onMessage: msg, onDisconnect: disc };
    },
    onMessage: makeEvent<[unknown, unknown, ((response?: unknown) => void)?]>(),
  };

  const api = {
    runtime,
    tabs: tabsApi,
    tabGroups: tabGroupsApi,
    windows: { update: async (_id: number, p: { width?: number; height?: number }) => ({ width: p.width, height: p.height }) },
    scripting,
    webNavigation,
    webRequest,
    storage: { local: { get: async () => ({}), set: async () => {} } },
  };

  return {
    api,
    tabs,
    created,
    closed,
    grouped,
    groupsTouched,
    sentMessages,
    scriptInjections,
    captureTabCalls,
    captureVisibleTabCalls,
    webNavigation,
    webRequest,
    runtime,
    addTab: (tab: FakeTab) => tabs.set(tab.id, tab),
  };
}

function createShellAdapter(options: ShellFakeOptions) {
  const fake = createShellFake(options);
  const adapter =
    options.kind === "chrome"
      ? new ChromePlatformAdapter(fake.api as unknown as ChromeApi)
      : new FirefoxPlatformAdapter(fake.api as unknown as FirefoxApi);
  return { fake, adapter };
}

const F512_REDIRECT_MODES = [
  { name: "webRequest observes both redirects", webRequest: true, observePriorRedirect: true },
  { name: "webRequest misses the prior redirect", webRequest: true, observePriorRedirect: false },
  { name: "no webRequest.onBeforeRedirect", webRequest: false, observePriorRedirect: false },
] as const;

async function replayF512RedirectTrace(kind: "chrome" | "firefox", mode: (typeof F512_REDIRECT_MODES)[number]): Promise<LiveTabIdentity> {
  const fake = createShellFake({ kind });
  if (!mode.webRequest) {
    const webRequest: Partial<typeof fake.webRequest> = fake.webRequest;
    delete webRequest.onBeforeRedirect;
  }
  const adapter =
    kind === "chrome" ? new ChromePlatformAdapter(fake.api as unknown as ChromeApi) : new FirefoxPlatformAdapter(fake.api as unknown as FirefoxApi);
  const emitRedirect = (url: string, redirectUrl: string): void => {
    if (!mode.webRequest) return;
    fake.webRequest.onBeforeRedirect.emit({ tabId: 1, frameId: 0, url, redirectUrl, requestId: `redirect-${url}`, method: "GET" });
  };
  fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
  await adapter.getTabIdentity("1", "0");

  fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://app.example/landing", timeStamp: 100 });
  if (mode.observePriorRedirect) emitRedirect("https://app.example/landing", "https://app.example/setup");
  fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://app.example/setup", documentId: "doc-setup", timeStamp: 120 });
  await drainMicrotasks();

  const navigation = adapter.navigateTab("1", "https://app.example/entry", new AbortController().signal);
  await drainMicrotasks();
  fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://app.example/entry", timeStamp: 200 });
  emitRedirect("https://app.example/entry", "https://app.example/landing");
  fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://app.example/landing", documentId: "doc-landing", timeStamp: 220 });
  const probe = await Promise.race([navigation.then(() => "settled"), drainMicrotasks().then(() => "pending")]);
  expect(probe).toBe("settled");
  return navigation;
}

const F517_CANCELLED_PRIOR_MODES = [
  { name: "webRequest, prior cancelled at its start URL", webRequest: true, cancelledUrl: "https://app.example/older" },
  { name: "webRequest, prior cancelled at its redirect URL", webRequest: true, cancelledUrl: "https://app.example/shared" },
  { name: "no webRequest, prior cancelled at its start URL", webRequest: false, cancelledUrl: "https://app.example/older" },
  { name: "no webRequest, prior cancelled at its redirect URL", webRequest: false, cancelledUrl: "https://app.example/shared" },
] as const;

async function replayF517CancelledPriorTrace(kind: "chrome" | "firefox", mode: (typeof F517_CANCELLED_PRIOR_MODES)[number]): Promise<LiveTabIdentity> {
  const fake = createShellFake({ kind });
  if (!mode.webRequest) {
    const webRequest: Partial<typeof fake.webRequest> = fake.webRequest;
    delete webRequest.onBeforeRedirect;
  }
  const adapter =
    kind === "chrome" ? new ChromePlatformAdapter(fake.api as unknown as ChromeApi) : new FirefoxPlatformAdapter(fake.api as unknown as FirefoxApi);
  const emitRedirect = (url: string, redirectUrl: string): void => {
    if (!mode.webRequest) return;
    fake.webRequest.onBeforeRedirect.emit({ tabId: 1, frameId: 0, url, redirectUrl, requestId: `redirect-${url}`, method: "GET" });
  };
  fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
  await adapter.getTabIdentity("1", "0");

  fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://app.example/older", timeStamp: 100 });
  emitRedirect("https://app.example/older", "https://app.example/shared");

  const navigation = adapter.navigateTab("1", "https://app.example/current", new AbortController().signal);
  await drainMicrotasks();
  fake.webNavigation.onErrorOccurred.emit({ tabId: 1, frameId: 0, url: mode.cancelledUrl, error: "net::ERR_ABORTED", timeStamp: 150 });
  fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://app.example/current", timeStamp: 200 });
  emitRedirect("https://app.example/current", "https://app.example/shared");
  fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://app.example/shared", documentId: "doc-shared", timeStamp: 220 });
  const probe = await Promise.race([navigation.then(() => "settled"), drainMicrotasks().then(() => "pending")]);
  expect(probe).toBe("settled");
  return navigation;
}

// Firefox 161 ext-webNavigation.js hands every listener its own cloned details object.
async function replayClonedDeliveryTrace(kind: "chrome" | "firefox"): Promise<LiveTabIdentity> {
  const fake = createShellFake({ kind, cloneEventDetails: true });
  const adapter =
    kind === "chrome" ? new ChromePlatformAdapter(fake.api as unknown as ChromeApi) : new FirefoxPlatformAdapter(fake.api as unknown as FirefoxApi);
  const emitRedirect = (url: string, redirectUrl: string): void => {
    fake.webRequest.onBeforeRedirect.emit({ tabId: 1, frameId: 0, url, redirectUrl, requestId: `redirect-${url}`, method: "GET" });
  };
  fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
  await adapter.getTabIdentity("1", "0");

  fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://app.example/older", timeStamp: 100 });
  emitRedirect("https://app.example/older", "https://app.example/shared");

  const navigation = adapter.navigateTab("1", "https://app.example/current", new AbortController().signal);
  await drainMicrotasks();
  fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://app.example/current", timeStamp: 200 });
  emitRedirect("https://app.example/current", "https://app.example/shared");
  fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://app.example/shared", documentId: "doc-older", timeStamp: 210 });
  const early = await Promise.race([navigation.then(() => "settled", () => "rejected"), drainMicrotasks().then(() => "pending")]);
  expect(early).toBe("pending");
  fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://app.example/shared", documentId: "doc-current", timeStamp: 220 });
  const probe = await Promise.race([navigation.then(() => "settled"), drainMicrotasks().then(() => "pending")]);
  expect(probe).toBe("settled");
  return navigation;
}

describe("ChromePlatformAdapter hardening", () => {
  it("executePageScript uses documentIds only for native documents and fails closed for synthetic ids", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    const nativeId = "NATIVE-DOC-1";
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: nativeId });
    await drainMicrotasks();
    const identity = await adapter.getTabIdentity("1", "0");
    expect(identity?.document_id).toBe(nativeId);
    expect(identity?.native_document_id).toBe(true);

    const result = await adapter.executePageScript("1", "0", nativeId, "return 1", new AbortController().signal);
    expect(result).toEqual({ ran: true });
    const injection = fake.scriptInjections[0]!;
    expect(injection.target).toEqual({ tabId: 1, documentIds: [nativeId] });
    expect(injection.target.frameIds).toBeUndefined();
    expect(injection.target.documentIds).toEqual([nativeId]);

    const synthetic = await adapter.getTabIdentity("1", "1");
    expect(synthetic).toBeNull();
    fake.addTab({ id: 2, windowId: 1, url: "https://example.com/synthetic", active: false });
    const syntheticIdentity = await adapter.getTabIdentity("2", "0");
    expect(syntheticIdentity?.native_document_id).toBe(false);
    await expectProtocolErrorAsync(
      () => adapter.executePageScript("2", "0", syntheticIdentity!.document_id, "return 1", new AbortController().signal),
      "tool_unavailable",
    );
    expect(fake.scriptInjections).toHaveLength(1);
  });

  it("navigateTab waits for webNavigation.onCommitted instead of resolving when tabs.update returns pending (#3/#8/F372)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    await adapter.getTabIdentity("1", "0");
    let settled = false;
    const navigation = adapter.navigateTab("1", "https://example.com/next", new AbortController().signal).then((identity) => {
      settled = true;
      return identity;
    });
    await drainMicrotasks();
    expect(settled).toBe(false);
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://example.com/next" });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/next", documentId: "chrome-doc-next" });
    const identity = await navigation;
    expect(settled).toBe(true);
    expect(identity.document_id).toBe("chrome-doc-next");
    expect(identity.origin).toBe("https://example.com");
  });

  it("captureScreenshot discards pixels on an A→B→A active tab switch during captureVisibleTab (#7/F375)", async () => {
    const { fake, adapter } = createShellAdapter({
      kind: "chrome",
      onCapture: () => {
        for (const tab of fake.tabs.values()) tab.active = tab.id === 2;
        fake.api.tabs.onActivated.emit({ tabId: 2, windowId: 1 });
        for (const tab of fake.tabs.values()) tab.active = tab.id === 1;
        fake.api.tabs.onActivated.emit({ tabId: 1, windowId: 1 });
      },
    });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/a", active: true });
    fake.addTab({ id: 2, windowId: 1, url: "https://example.com/b", active: false });
    await expectProtocolErrorAsync(() => adapter.captureScreenshot("1", { format: "png" }), "identity_mismatch");
  });

  it("captureScreenshot rejects when tabs.onActivated fires during the final await tabs.query after captureVisibleTab resolved (#7/F375)", async () => {
    let queryCount = 0;
    let fakeRef: ReturnType<typeof createShellFake> | null = null;
    const { fake, adapter } = createShellAdapter({
      kind: "chrome",
      onQuery: (queryInfo) => {
        if (!queryInfo.active) return;
        queryCount += 1;
        // First query is before captureVisibleTab; the second is the post-capture await.
        if (queryCount === 2) {
          fakeRef?.api.tabs.onActivated.emit({ tabId: 2, windowId: 1 });
        }
      },
    });
    fakeRef = fake;
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/a", active: true });
    fake.addTab({ id: 2, windowId: 1, url: "https://example.com/b", active: false });
    const error = await expectProtocolErrorAsync(
      () => adapter.captureScreenshot("1", { format: "png" }),
      "identity_mismatch",
    );
    expect(error.message).toContain("active tab changed");
    expect(fake.captureVisibleTabCalls).toHaveLength(1);
    expect(queryCount).toBe(2);
  });

  it("rejects a concurrent navigateTab on the same tab with ProtocolError(internal) without stealing the first navigation commit (#8)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    await adapter.getTabIdentity("1", "0");
    const first = adapter.navigateTab("1", "https://example.com/first", new AbortController().signal);
    await drainMicrotasks();
    await expectProtocolErrorAsync(
      () => adapter.navigateTab("1", "https://example.com/second", new AbortController().signal),
      "internal",
    );
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://example.com/first" });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/first", documentId: "chrome-doc-first" });
    const identity = await first;
    expect(identity.url).toBe("https://example.com/first");
    expect(identity.document_id).toBe("chrome-doc-first");
  });

  it("navigateTab completes a same-document #hash fragment navigation via onReferenceFragmentUpdated (#8)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: "chrome-doc-hash" });
    await drainMicrotasks();
    const before = await adapter.getTabIdentity("1", "0");
    expect(before?.native_document_id).toBe(true);
    const navigation = adapter.navigateTab("1", "https://example.com/page#section", new AbortController().signal);
    await drainMicrotasks();
    fake.webNavigation.onReferenceFragmentUpdated.emit({
      tabId: 1,
      frameId: 0,
      url: "https://example.com/page#section",
      documentId: "chrome-doc-hash",
    });
    const identity = await navigation;
    expect(identity.url).toBe("https://example.com/page#section");
    expect(identity.document_id).toBe("chrome-doc-hash");
    expect(identity.origin).toBe("https://example.com");
  });

  it("executePageScript dispatches the MAIN-world abort event via scripting.executeScript on signal abort (#4/F374)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome", holdFirstExecuteScript: true });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: "chrome-doc-abort" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");
    const controller = new AbortController();
    const run = adapter.executePageScript("1", "0", "chrome-doc-abort", "return 1", controller.signal);
    expect(fake.scriptInjections).toHaveLength(1);
    const abortReason = new ProtocolError("stopped", "Call aborted");
    controller.abort(abortReason);
    await expectProtocolErrorAsync(() => run, "stopped");
    await drainMicrotasks();
    expect(fake.scriptInjections).toHaveLength(2);
    const abortInjection = fake.scriptInjections[1]!;
    expect(abortInjection.world).toBe("MAIN");
    expect(abortInjection.target).toEqual({ tabId: 1, documentIds: ["chrome-doc-abort"] });
    expect(typeof abortInjection.args?.[0]).toBe("string");
    expect(String(abortInjection.args?.[0])).toContain("__akort_stop_");
  });

  it("abortDocumentScripts dispatches __akort_stop_binding_<bindingId> (or documentId when omitted) into the pinned MAIN world (#4/F374, F498)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: "chrome-doc-stop" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");
    await adapter.abortDocumentScripts("1", "chrome-doc-stop", "b1");
    expect(fake.scriptInjections).toHaveLength(1);
    const injection = fake.scriptInjections[0]!;
    expect(injection.world).toBe("MAIN");
    expect(injection.target).toEqual({ tabId: 1, documentIds: ["chrome-doc-stop"] });
    expect(injection.args).toEqual(["__akort_stop_binding_b1"]);

    await adapter.abortDocumentScripts("1", "chrome-doc-stop");
    expect(fake.scriptInjections).toHaveLength(2);
    expect(fake.scriptInjections[1]?.args).toEqual(["__akort_stop_binding_chrome-doc-stop"]);

    await adapter.abortDocumentScripts("1", "chrome-doc-unknown", "b1");
    expect(fake.scriptInjections).toHaveLength(2);
  });

  it("navigateTab ignores stale pre-target onCommitted/onErrorOccurred and resolves with the onBeforeNavigate-attributed commit (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/old", documentId: "chrome-doc-old" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");

    let settled = false;
    const navigation = adapter.navigateTab("1", "https://example.com/next", new AbortController().signal).then((identity) => {
      settled = true;
      return identity;
    });
    await drainMicrotasks();
    // Stale events for the previous navigation arrive before onBeforeNavigate for the target URL.
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/old", documentId: "chrome-doc-stale" });
    fake.webNavigation.onErrorOccurred.emit({ tabId: 1, frameId: 0, url: "https://example.com/old", error: "net::ERR_ABORTED" });
    await drainMicrotasks();
    expect(settled).toBe(false);

    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://example.com/next" });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/next", documentId: "chrome-doc-next" });
    const identity = await navigation;
    expect(settled).toBe(true);
    expect(identity.url).toBe("https://example.com/next");
    expect(identity.document_id).toBe("chrome-doc-next");
  });

  it("navigateTab ignores stale onErrorOccurred/onCommitted from a prior pending navigation after ours arms (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/old", documentId: "chrome-doc-old" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");

    let settled = false;
    const navigation = adapter.navigateTab("1", "https://target.example/page", new AbortController().signal).then((identity) => {
      settled = true;
      return identity;
    });
    await drainMicrotasks();
    // Prior pending navigation announces itself before our target arms.
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://slow-old.example/page" });
    // Our target arms the call.
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://target.example/page" });
    // Stale events for the prior navigation arrive after arming and must be ignored.
    fake.webNavigation.onErrorOccurred.emit({ tabId: 1, frameId: 0, url: "https://slow-old.example/page", error: "net::ERR_ABORTED" });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://slow-old.example/page", documentId: "chrome-doc-slow-old" });
    await drainMicrotasks();
    expect(settled).toBe(false);

    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", documentId: "chrome-doc-target" });
    const identity = await navigation;
    expect(settled).toBe(true);
    expect(identity.url).toBe("https://target.example/page");
    expect(identity.document_id).toBe("chrome-doc-target");
  });

  it("navigateTab ignores pre-existing pending webNavigation before attach and settles only on the target commit (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/old", documentId: "chrome-doc-old" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");
    // Prior navigation fires onBeforeNavigate before navigateTab attaches (tracked by the constructor listener).
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://preexisting-slow.example", timeStamp: 100 });

    let settled = false;
    const navigation = adapter.navigateTab("1", "https://target.example/page", new AbortController().signal).then((identity) => {
      settled = true;
      return identity;
    });
    await drainMicrotasks();
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", timeStamp: 200 });
    // Stale commit for the pre-existing navigation arrives later with a fresh documentId; must be ignored.
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://preexisting-slow.example", documentId: "chrome-doc-preexisting", timeStamp: 300 });
    await drainMicrotasks();
    expect(settled).toBe(false);

    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", documentId: "chrome-doc-target", timeStamp: 400 });
    const identity = await navigation;
    expect(settled).toBe(true);
    expect(identity.url).toBe("https://target.example/page");
    expect(identity.document_id).toBe("chrome-doc-target");
  });

  it("navigateTab ignores a pre-existing pending navigation reported only via tab.pendingUrl (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({
      id: 1,
      windowId: 1,
      url: "https://example.com/old",
      pendingUrl: "https://preexisting-slow.example",
      active: true,
    });
    await adapter.getTabIdentity("1", "0");
    const navigation = adapter.navigateTab("1", "https://target.example/page", new AbortController().signal);
    await drainMicrotasks();
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", timeStamp: 200 });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://preexisting-slow.example", documentId: "chrome-doc-preexisting", timeStamp: 300 });
    await drainMicrotasks();
    // Redundant but explicit guard: the stale commit must not have settled navigateTab.
    const probe = await Promise.race([navigation.then(() => "settled"), drainMicrotasks().then(() => "pending")]);
    expect(probe).toBe("pending");
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", documentId: "chrome-doc-target", timeStamp: 400 });
    const identity = await navigation;
    expect(identity.url).toBe("https://target.example/page");
    expect(identity.document_id).toBe("chrome-doc-target");
  });

  it("navigateTab settles only on a redirect tracked from the target URL and ignores a pre-existing pending navigation (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
    await adapter.getTabIdentity("1", "0");
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://preexisting-slow.example", timeStamp: 100 });
    const navigation = adapter.navigateTab("1", "https://target.example/page", new AbortController().signal);
    await drainMicrotasks();
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", timeStamp: 200 });
    fake.webRequest.onBeforeRedirect.emit({
      tabId: 1,
      frameId: 0,
      url: "https://target.example/page",
      redirectUrl: "https://redirected.example/final",
      requestId: "redirect-1",
      requestHeaders: {},
      responseHeaders: {},
    } as unknown as ChromeWebRequestDetails);
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://preexisting-slow.example", documentId: "chrome-doc-preexisting", timeStamp: 300 });
    const probe = await Promise.race([navigation.then(() => "settled"), drainMicrotasks().then(() => "pending")]);
    expect(probe).toBe("pending");
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://redirected.example/final", documentId: "chrome-doc-redirected", timeStamp: 400 });
    const identity = await navigation;
    expect(identity.url).toBe("https://redirected.example/final");
    expect(identity.document_id).toBe("chrome-doc-redirected");
  });

  it.each(F512_REDIRECT_MODES)("navigateTab resolves on a redirect to a URL a completed prior navigation started from ($name) (F512)", async (mode) => {
    const identity = await replayF512RedirectTrace("chrome", mode);
    expect(identity.url).toBe("https://app.example/landing");
    expect(identity.document_id).toBe("doc-landing");
  });

  it.each(F517_CANCELLED_PRIOR_MODES)("navigateTab resolves on a redirect to a URL a cancelled prior navigation also reached ($name) (F517)", async (mode) => {
    const identity = await replayF517CancelledPriorTrace("chrome", mode);
    expect(identity.url).toBe("https://app.example/shared");
    expect(identity.document_id).toBe("doc-shared");
  });

  it("navigateTab ignores an older prior commit under cloned per-listener event delivery (Firefox 161)", async () => {
    const identity = await replayClonedDeliveryTrace("chrome");
    expect(identity.document_id).toBe("doc-current");
  });

  it("navigateTab rejects with identity_mismatch when a competing navigation arms after ours (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
    await adapter.getTabIdentity("1", "0");
    const navigation = adapter.navigateTab("1", "https://target.example/page", new AbortController().signal);
    await drainMicrotasks();
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://target.example/page" });
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://hijack.example/page" });
    await expectProtocolErrorAsync(() => navigation, "identity_mismatch");
  });

  it("captureScreenshot discards pixels and throws identity_mismatch if the active tab switches mid-capture", async () => {
    const { fake, adapter } = createShellAdapter({
      kind: "chrome",
      onCapture: () => {
        const other = fake.tabs.get(2);
        if (other) {
          for (const tab of fake.tabs.values()) tab.active = tab.id === 2;
        }
      },
    });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/a", active: true });
    fake.addTab({ id: 2, windowId: 1, url: "https://example.com/b", active: false });
    await expectProtocolErrorAsync(
      () => adapter.captureScreenshot("1", { format: "png" }),
      "identity_mismatch",
    );
  });

  it("webRequest ignores unmanaged tabs, drops unattributed child frames and deletes failed requests", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "chrome" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.addTab({ id: 2, windowId: 1, url: "https://example.com/managed", active: false });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: "chrome-doc-1" });
    fake.webNavigation.onCommitted.emit({ tabId: 2, frameId: 0, url: "https://example.com/managed", documentId: "chrome-doc-2" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");
    await adapter.getTabIdentity("2", "0");
    adapter.setManagedTabs(new Set(["2"]));

    fake.webRequest.onSendHeaders.emit({
      requestId: "unmanaged",
      tabId: 1,
      frameId: 0,
      url: "https://example.com/unmanaged",
      method: "GET",
      initiator: "https://example.com",
      documentUrl: "https://example.com/page",
      documentId: "chrome-doc-1",
    });
    fake.webRequest.onSendHeaders.emit({
      requestId: "child-unattributed",
      tabId: 2,
      frameId: 5,
      url: "https://cdn.example/x.js",
      method: "GET",
      initiator: "https://cdn.example",
      documentUrl: "https://cdn.example/frame",
    });
    fake.webRequest.onSendHeaders.emit({
      requestId: "attributed-child",
      tabId: 2,
      frameId: 5,
      url: "https://cdn.example/y.js",
      method: "GET",
      initiator: "https://cdn.example",
      documentUrl: "https://cdn.example/frame",
      documentId: "chrome-doc-2",
    });
    fake.webRequest.onSendHeaders.emit({
      requestId: "missing-document-id",
      tabId: 2,
      frameId: 0,
      url: "https://example.com/no-doc-id",
      method: "GET",
      initiator: "https://example.com",
      documentUrl: "https://example.com/managed",
    });
    fake.webRequest.onSendHeaders.emit({
      requestId: "ok",
      tabId: 2,
      frameId: 0,
      url: "https://example.com/ok",
      method: "GET",
      initiator: "https://example.com",
      documentUrl: "https://example.com/managed",
      documentId: "chrome-doc-2",
    });
    fake.webRequest.onErrorOccurred.emit({
      requestId: "ok",
      tabId: 2,
      frameId: 0,
      url: "https://example.com/ok",
      method: "GET",
      initiator: "https://example.com",
      documentUrl: "https://example.com/managed",
      documentId: "chrome-doc-2",
    });

    const unmanaged = await adapter.getNetworkRequests("1");
    expect(unmanaged).toEqual([]);

    const requests = await adapter.getNetworkRequests("2");
    expect(requests.map((r) => r.request_id)).toEqual(["ok"]);
    expect(requests.map((r) => r.request_id)).not.toContain("missing-document-id");
    expect(requests[0]?.document_id).toBe("chrome-doc-2");
    expect(requests[0]?.request_id).not.toBe("child-unattributed");

    // A request without details.documentId is never attributed to the current frame's document.
    const isolated = createShellAdapter({ kind: "chrome" });
    isolated.fake.addTab({ id: 2, windowId: 1, url: "https://example.com/managed", active: true });
    isolated.fake.webNavigation.onCommitted.emit({
      tabId: 2,
      frameId: 0,
      url: "https://example.com/managed",
      documentId: "chrome-doc-isolated",
    });
    await drainMicrotasks();
    await isolated.adapter.getTabIdentity("2", "0");
    isolated.adapter.setManagedTabs(new Set(["2"]));
    isolated.fake.webRequest.onSendHeaders.emit({
      requestId: "no-document-id",
      tabId: 2,
      frameId: 0,
      url: "https://example.com/secret",
      method: "GET",
      initiator: "https://example.com",
      documentUrl: "https://example.com/managed",
    });
    expect(await isolated.adapter.getNetworkRequests("2")).toEqual([]);

    // After onErrorOccurred the pending entry is gone, so a later onCompleted cannot stamp a status.
    fake.webRequest.onCompleted.emit({
      requestId: "ok",
      tabId: 2,
      frameId: 0,
      url: "https://example.com/ok",
      method: "GET",
      initiator: "https://example.com",
      documentUrl: "https://example.com/managed",
      documentId: "chrome-doc-2",
      statusCode: 500,
    });
    const after = await adapter.getNetworkRequests("2");
    expect(after[0]?.status).toBeUndefined();
  });
});

describe("FirefoxPlatformAdapter hardening", () => {
  it("executePageScript passes only documentIds and fails closed on synthetic documents", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    const nativeId = "ff-doc-1";
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: nativeId });
    await drainMicrotasks();
    const identity = await adapter.getTabIdentity("1", "0");
    expect(identity?.document_id).toBe(nativeId);
    expect(identity?.native_document_id).toBe(true);
    await adapter.executePageScript("1", "0", nativeId, "return 1", new AbortController().signal);
    const injection = fake.scriptInjections[0]!;
    expect(injection.target).toEqual({ tabId: 1, documentIds: [nativeId] });
    expect(injection.target.frameIds).toBeUndefined();

    fake.addTab({ id: 2, windowId: 1, url: "https://example.com/synthetic", active: false });
    const synthetic = await adapter.getTabIdentity("2", "0");
    expect(synthetic?.native_document_id).toBe(false);
    await expectProtocolErrorAsync(
      () => adapter.executePageScript("2", "0", synthetic!.document_id, "return 1", new AbortController().signal),
      "tool_unavailable",
    );
    expect(fake.scriptInjections).toHaveLength(1);
  });

  it("navigateTab waits for webNavigation.onCommitted instead of resolving when tabs.update returns pending (#3/#8/F372)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    await adapter.getTabIdentity("1", "0");
    let settled = false;
    const navigation = adapter.navigateTab("1", "https://example.com/next", new AbortController().signal).then((identity) => {
      settled = true;
      return identity;
    });
    await drainMicrotasks();
    expect(settled).toBe(false);
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://example.com/next" });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/next", documentId: "ff-doc-next" });
    const identity = await navigation;
    expect(settled).toBe(true);
    expect(identity.document_id).toBe("ff-doc-next");
    expect(identity.origin).toBe("https://example.com");
  });

  it("captureScreenshot prefers tab-pinned tabs.captureTab(tabId, ...) (#7/F375)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox", withCaptureTab: true });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/a", active: false });
    fake.addTab({ id: 2, windowId: 1, url: "https://example.com/b", active: true });
    await adapter.getTabIdentity("1", "0");
    const shot = await adapter.captureScreenshot("1", { format: "png" });
    expect(shot).toMatchObject({ mime_type: "image/png", data_base64: "aGVsbG8=" });
    expect(fake.captureTabCalls).toEqual([{ tabId: 1, options: { format: "png" } }]);
    expect(fake.captureVisibleTabCalls).toEqual([]);
  });

  it("executePageScript dispatches the MAIN-world abort event via scripting.executeScript on signal abort (#4/F374)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox", holdFirstExecuteScript: true });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: "ff-doc-abort" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");
    const controller = new AbortController();
    const run = adapter.executePageScript("1", "0", "ff-doc-abort", "return 1", controller.signal);
    expect(fake.scriptInjections).toHaveLength(1);
    controller.abort(new ProtocolError("stopped", "Call aborted"));
    await expectProtocolErrorAsync(() => run, "stopped");
    await drainMicrotasks();
    expect(fake.scriptInjections).toHaveLength(2);
    const abortInjection = fake.scriptInjections[1]!;
    expect(abortInjection.world).toBe("MAIN");
    expect(abortInjection.target).toEqual({ tabId: 1, documentIds: ["ff-doc-abort"] });
    expect(typeof abortInjection.args?.[0]).toBe("string");
    expect(String(abortInjection.args?.[0])).toContain("__akort_abort_");
  });

  it("abortDocumentScripts dispatches __akort_stop_binding_<bindingId> (or documentId when omitted) into the pinned MAIN world (#4/F374, F498)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: "ff-doc-stop" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");
    await adapter.abortDocumentScripts("1", "ff-doc-stop", "b1");
    expect(fake.scriptInjections).toHaveLength(1);
    const injection = fake.scriptInjections[0]!;
    expect(injection.world).toBe("MAIN");
    expect(injection.target).toEqual({ tabId: 1, documentIds: ["ff-doc-stop"] });
    expect(injection.args).toEqual(["__akort_stop_binding_b1"]);

    await adapter.abortDocumentScripts("1", "ff-doc-stop");
    expect(fake.scriptInjections).toHaveLength(2);
    expect(fake.scriptInjections[1]?.args).toEqual(["__akort_stop_binding_ff-doc-stop"]);

    await adapter.abortDocumentScripts("1", "ff-doc-unknown", "b1");
    expect(fake.scriptInjections).toHaveLength(2);
  });

  it("navigateTab ignores stale pre-target onCommitted/onErrorOccurred and resolves with the onBeforeNavigate-attributed commit (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/old", documentId: "ff-doc-old" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");

    let settled = false;
    const navigation = adapter.navigateTab("1", "https://example.com/next", new AbortController().signal).then((identity) => {
      settled = true;
      return identity;
    });
    await drainMicrotasks();
    // Stale events for the previous navigation arrive before onBeforeNavigate for the target URL.
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/old", documentId: "ff-doc-stale" });
    fake.webNavigation.onErrorOccurred.emit({ tabId: 1, frameId: 0, url: "https://example.com/old", error: "NS_BINDING_ABORTED" });
    await drainMicrotasks();
    expect(settled).toBe(false);

    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://example.com/next" });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/next", documentId: "ff-doc-next" });
    const identity = await navigation;
    expect(settled).toBe(true);
    expect(identity.url).toBe("https://example.com/next");
    expect(identity.document_id).toBe("ff-doc-next");
  });

  it("navigateTab ignores stale onErrorOccurred/onCommitted from a prior pending navigation after ours arms (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/old", documentId: "ff-doc-old" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");

    let settled = false;
    const navigation = adapter.navigateTab("1", "https://target.example/page", new AbortController().signal).then((identity) => {
      settled = true;
      return identity;
    });
    await drainMicrotasks();
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://slow-old.example/page" });
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://target.example/page" });
    fake.webNavigation.onErrorOccurred.emit({ tabId: 1, frameId: 0, url: "https://slow-old.example/page", error: "NS_BINDING_ABORTED" });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://slow-old.example/page", documentId: "ff-doc-slow-old" });
    await drainMicrotasks();
    expect(settled).toBe(false);

    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", documentId: "ff-doc-target" });
    const identity = await navigation;
    expect(settled).toBe(true);
    expect(identity.url).toBe("https://target.example/page");
    expect(identity.document_id).toBe("ff-doc-target");
  });

  it.each(F512_REDIRECT_MODES)("navigateTab resolves on a redirect to a URL a completed prior navigation started from ($name) (F512)", async (mode) => {
    const identity = await replayF512RedirectTrace("firefox", mode);
    expect(identity.url).toBe("https://app.example/landing");
    expect(identity.document_id).toBe("doc-landing");
  });

  it.each(F517_CANCELLED_PRIOR_MODES)("navigateTab resolves on a redirect to a URL a cancelled prior navigation also reached ($name) (F517)", async (mode) => {
    const identity = await replayF517CancelledPriorTrace("firefox", mode);
    expect(identity.url).toBe("https://app.example/shared");
    expect(identity.document_id).toBe("doc-shared");
  });

  it("navigateTab ignores an older prior commit under cloned per-listener event delivery (Firefox 161)", async () => {
    const identity = await replayClonedDeliveryTrace("firefox");
    expect(identity.document_id).toBe("doc-current");
  });

  it("navigateTab rejects with identity_mismatch when a competing navigation arms after ours (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
    await adapter.getTabIdentity("1", "0");
    const navigation = adapter.navigateTab("1", "https://target.example/page", new AbortController().signal);
    await drainMicrotasks();
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://target.example/page" });
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://hijack.example/page" });
    await expectProtocolErrorAsync(() => navigation, "identity_mismatch");
  });

  it("navigateTab ignores pre-existing pending webNavigation before attach and settles only on the target commit (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/old", documentId: "ff-doc-old" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");
    // Prior navigation fires onBeforeNavigate before navigateTab attaches (tracked by the constructor listener).
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://preexisting-slow.example", timeStamp: 100 });

    let settled = false;
    const navigation = adapter.navigateTab("1", "https://target.example/page", new AbortController().signal).then((identity) => {
      settled = true;
      return identity;
    });
    await drainMicrotasks();
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", timeStamp: 200 });
    // Stale commit for the pre-existing navigation arrives later with a fresh documentId; must be ignored.
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://preexisting-slow.example", documentId: "ff-doc-preexisting", timeStamp: 300 });
    await drainMicrotasks();
    expect(settled).toBe(false);

    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", documentId: "ff-doc-target", timeStamp: 400 });
    const identity = await navigation;
    expect(settled).toBe(true);
    expect(identity.url).toBe("https://target.example/page");
    expect(identity.document_id).toBe("ff-doc-target");
  });

  it("navigateTab ignores a pre-existing pending navigation reported only via tab.pendingUrl (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({
      id: 1,
      windowId: 1,
      url: "https://example.com/old",
      pendingUrl: "https://preexisting-slow.example",
      active: true,
    });
    await adapter.getTabIdentity("1", "0");
    const navigation = adapter.navigateTab("1", "https://target.example/page", new AbortController().signal);
    await drainMicrotasks();
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", timeStamp: 200 });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://preexisting-slow.example", documentId: "ff-doc-preexisting", timeStamp: 300 });
    await drainMicrotasks();
    const probe = await Promise.race([navigation.then(() => "settled"), drainMicrotasks().then(() => "pending")]);
    expect(probe).toBe("pending");
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", documentId: "ff-doc-target", timeStamp: 400 });
    const identity = await navigation;
    expect(identity.url).toBe("https://target.example/page");
    expect(identity.document_id).toBe("ff-doc-target");
  });

  it("navigateTab settles only on a redirect tracked from the target URL and ignores a pre-existing pending navigation (#8/F486)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/old", active: true });
    await adapter.getTabIdentity("1", "0");
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://preexisting-slow.example", timeStamp: 100 });
    const navigation = adapter.navigateTab("1", "https://target.example/page", new AbortController().signal);
    await drainMicrotasks();
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://target.example/page", timeStamp: 200 });
    fake.webRequest.onBeforeRedirect.emit({
      tabId: 1,
      frameId: 0,
      url: "https://target.example/page",
      redirectUrl: "https://redirected.example/final",
      requestId: "redirect-1",
      requestHeaders: {},
      responseHeaders: {},
    } as unknown as FirefoxWebRequestDetails);
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://preexisting-slow.example", documentId: "ff-doc-preexisting", timeStamp: 300 });
    const probe = await Promise.race([navigation.then(() => "settled"), drainMicrotasks().then(() => "pending")]);
    expect(probe).toBe("pending");
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://redirected.example/final", documentId: "ff-doc-redirected", timeStamp: 400 });
    const identity = await navigation;
    expect(identity.url).toBe("https://redirected.example/final");
    expect(identity.document_id).toBe("ff-doc-redirected");
  });

  it("recordContentReady mints a fresh synthetic document_id and fires onTabChanged on a same-origin reload token change (#6/F373)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page" });
    await drainMicrotasks();
    const seen: LiveTabIdentity[] = [];
    const firefox = adapter as FirefoxPlatformAdapter;
    firefox.onTabChanged((tab) => seen.push(tab));
    firefox.recordContentReady(1, 0, "tok-1", "https://example.com");
    await drainMicrotasks();
    const first = await adapter.getTabIdentity("1", "0");
    expect(first?.native_document_id).toBe(false);
    expect(first?.document_token).toBe("tok-1");

    seen.length = 0;
    firefox.recordContentReady(1, 0, "tok-2", "https://example.com");
    await drainMicrotasks();
    const second = await adapter.getTabIdentity("1", "0");
    expect(second?.document_id).not.toBe(first?.document_id);
    expect(second?.document_token).toBe("tok-2");
    expect(seen.some((tab) => tab.document_id === second?.document_id && tab.document_token === "tok-2")).toBe(true);
  });

  it("recordContentReady ignores a mismatched senderDocumentId for a tracked native document (#6/F373)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: "ff-native-doc-1" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");

    const firefox = adapter as FirefoxPlatformAdapter;
    firefox.recordContentReady(1, 0, "tok-good", "https://example.com", "ff-native-doc-1");
    await drainMicrotasks();
    const before = await adapter.getTabIdentity("1", "0");
    expect(before?.document_token).toBe("tok-good");

    firefox.recordContentReady(1, 0, "tok-stale", "https://example.com", "ff-native-doc-stale");
    await drainMicrotasks();
    const after = await adapter.getTabIdentity("1", "0");
    expect(after?.document_id).toBe("ff-native-doc-1");
    expect(after?.document_token).toBe("tok-good");
  });

  it("installConsoleHook rejects when scripting.executeScript returns an injection error so runtime retries (P2)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: "ff-doc-console" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");
    fake.api.scripting.executeScript = async () => [{ error: new Error("blocked") }];
    await expect(adapter.installConsoleHook("1", "0", "ff-doc-console", "token-1")).rejects.toThrow("blocked");
  });

  it("captureScreenshot rejects a mid-capture active tab switch with identity_mismatch", async () => {
    const { fake, adapter } = createShellAdapter({
      kind: "firefox",
      onCapture: () => {
        for (const tab of fake.tabs.values()) tab.active = tab.id === 2;
      },
    });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/a", active: true });
    fake.addTab({ id: 2, windowId: 1, url: "https://example.com/b", active: false });
    await expectProtocolErrorAsync(() => adapter.captureScreenshot("1", { format: "png" }), "identity_mismatch");
  });

  it("webRequest ignores unmanaged tabs, drops unattributed child frames and deletes failed requests", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.addTab({ id: 2, windowId: 1, url: "https://example.com/managed", active: false });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: "ff-doc-1" });
    fake.webNavigation.onCommitted.emit({ tabId: 2, frameId: 0, url: "https://example.com/managed", documentId: "ff-doc-2" });
    await drainMicrotasks();
    await adapter.getTabIdentity("1", "0");
    await adapter.getTabIdentity("2", "0");
    adapter.setManagedTabs(new Set(["2"]));

    fake.webRequest.onSendHeaders.emit({
      requestId: "unmanaged",
      tabId: 1,
      frameId: 0,
      url: "https://example.com/unmanaged",
      method: "GET",
      originUrl: "https://example.com/page",
      documentId: "ff-doc-1",
    });
    fake.webRequest.onSendHeaders.emit({
      requestId: "child-unattributed",
      tabId: 2,
      frameId: 5,
      url: "https://cdn.example/x.js",
      method: "GET",
      originUrl: "https://cdn.example/frame",
    });
    fake.webRequest.onSendHeaders.emit({
      requestId: "attributed-child",
      tabId: 2,
      frameId: 5,
      url: "https://cdn.example/y.js",
      method: "GET",
      originUrl: "https://cdn.example/frame",
      documentId: "ff-doc-2",
    });
    fake.webRequest.onSendHeaders.emit({
      requestId: "missing-document-id",
      tabId: 2,
      frameId: 0,
      url: "https://example.com/no-doc-id",
      method: "GET",
      originUrl: "https://example.com/managed",
    });
    fake.webRequest.onSendHeaders.emit({
      requestId: "ok",
      tabId: 2,
      frameId: 0,
      url: "https://example.com/ok",
      method: "GET",
      originUrl: "https://example.com/managed",
      documentId: "ff-doc-2",
    });
    fake.webRequest.onErrorOccurred.emit({
      requestId: "ok",
      tabId: 2,
      frameId: 0,
      url: "https://example.com/ok",
      method: "GET",
      originUrl: "https://example.com/managed",
      documentId: "ff-doc-2",
    });

    expect(await adapter.getNetworkRequests("1")).toEqual([]);
    const firefoxRequests = await adapter.getNetworkRequests("2");
    expect(firefoxRequests.map((r) => r.request_id)).toEqual(["ok"]);
    expect(firefoxRequests.map((r) => r.request_id)).not.toContain("missing-document-id");
    expect(firefoxRequests[0]?.document_id).toBe("ff-doc-2");

    // A request without details.documentId is never attributed to the current frame's document.
    const isolated = createShellAdapter({ kind: "firefox" });
    isolated.fake.addTab({ id: 2, windowId: 1, url: "https://example.com/managed", active: true });
    isolated.fake.webNavigation.onCommitted.emit({
      tabId: 2,
      frameId: 0,
      url: "https://example.com/managed",
      documentId: "ff-doc-isolated",
    });
    await drainMicrotasks();
    await isolated.adapter.getTabIdentity("2", "0");
    isolated.adapter.setManagedTabs(new Set(["2"]));
    isolated.fake.webRequest.onSendHeaders.emit({
      requestId: "no-document-id",
      tabId: 2,
      frameId: 0,
      url: "https://example.com/secret",
      method: "GET",
      originUrl: "https://example.com/managed",
    });
    expect(await isolated.adapter.getNetworkRequests("2")).toEqual([]);

    // After onErrorOccurred the pending entry is gone, so a later onCompleted cannot stamp a status.
    fake.webRequest.onCompleted.emit({
      requestId: "ok",
      tabId: 2,
      frameId: 0,
      url: "https://example.com/ok",
      method: "GET",
      originUrl: "https://example.com/managed",
      documentId: "ff-doc-2",
      statusCode: 500,
    });
    const after = await adapter.getNetworkRequests("2");
    expect(after[0]?.status).toBeUndefined();
  });

  it("onCommitted mints a fresh synthetic document_id on same-URL reload", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page" });
    await drainMicrotasks();
    const first = await adapter.getTabIdentity("1", "0");
    expect(first?.native_document_id).toBe(false);
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page" });
    await drainMicrotasks();
    const second = await adapter.getTabIdentity("1", "0");
    expect(second?.document_id).not.toBe(first?.document_id);
    expect(second?.origin).toBe("https://example.com");
  });

  it("sendContentMessage passes native documentId to tabs.sendMessage when tracked natively (#6/F373)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: "ff-native-doc-1" });
    await drainMicrotasks();
    const identity = await adapter.getTabIdentity("1", "0");
    expect(identity?.native_document_id).toBe(true);
    expect(identity?.document_id).toBe("ff-native-doc-1");
    await adapter.sendContentMessage("1", "0", { type: "PING" }, new AbortController().signal, "ff-native-doc-1");
    expect(fake.sentMessages).toHaveLength(1);
    expect(fake.sentMessages[0]).toMatchObject({
      tabId: 1,
      message: { type: "PING" },
      options: { frameId: 0, documentId: "ff-native-doc-1" },
    });

    // A synthetic Firefox document omits documentId from the sendMessage options.
    fake.addTab({ id: 2, windowId: 1, url: "https://example.com/synth", active: false });
    const synth = await adapter.getTabIdentity("2", "0");
    expect(synth?.native_document_id).toBe(false);
    await adapter.sendContentMessage("2", "0", { type: "PING" }, new AbortController().signal, synth!.document_id);
    expect(fake.sentMessages[1]).toMatchObject({ tabId: 2, options: { frameId: 0 } });
    expect(fake.sentMessages[1]?.options).toEqual({ frameId: 0 });
  });

  it("rejects a concurrent navigateTab on the same tab with ProtocolError(internal) without stealing the first navigation commit (#8)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    await adapter.getTabIdentity("1", "0");
    const first = adapter.navigateTab("1", "https://example.com/first", new AbortController().signal);
    await drainMicrotasks();
    await expectProtocolErrorAsync(
      () => adapter.navigateTab("1", "https://example.com/second", new AbortController().signal),
      "internal",
    );
    fake.webNavigation.onBeforeNavigate.emit({ tabId: 1, frameId: 0, url: "https://example.com/first" });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/first", documentId: "ff-doc-first" });
    const identity = await first;
    expect(identity.url).toBe("https://example.com/first");
    expect(identity.document_id).toBe("ff-doc-first");
  });

  it("navigateTab completes a same-document #hash fragment navigation via onReferenceFragmentUpdated (#8)", async () => {
    const { fake, adapter } = createShellAdapter({ kind: "firefox" });
    fake.addTab({ id: 1, windowId: 1, url: "https://example.com/page", active: true });
    fake.webNavigation.onCommitted.emit({ tabId: 1, frameId: 0, url: "https://example.com/page", documentId: "ff-doc-hash" });
    await drainMicrotasks();
    const before = await adapter.getTabIdentity("1", "0");
    expect(before?.native_document_id).toBe(true);
    const navigation = adapter.navigateTab("1", "https://example.com/page#section", new AbortController().signal);
    await drainMicrotasks();
    fake.webNavigation.onReferenceFragmentUpdated.emit({
      tabId: 1,
      frameId: 0,
      url: "https://example.com/page#section",
      documentId: "ff-doc-hash",
    });
    const identity = await navigation;
    expect(identity.url).toBe("https://example.com/page#section");
    expect(identity.document_id).toBe("ff-doc-hash");
    expect(identity.origin).toBe("https://example.com");
  });
});

describe("Firefox popup sender validation (F376)", () => {
  async function loadFirefoxBackground() {
    const fake = createShellFake({ kind: "firefox" });
    const popupMessages: unknown[] = [];
    const statusResponse = {
      connected: false,
      daemon_connected: false,
      browser: "firefox",
      extension_version: "0.1.0",
      host_name: "dev.akort.browser_host",
      active_tab: null,
      bindings: [],
    };
    (fake.runtime.onMessage as unknown as { addListener: (l: (msg: unknown, sender: { url?: string; tab?: { id?: number }; id?: string }) => unknown) => void }).addListener;
    const state = { statusCalls: 0 };
    // Build a fake browser background API that responds to POPUP_GET_STATUS.
    const backgroundApi = {
      ...fake.api,
      runtime: {
        ...fake.api.runtime,
        onMessage: {
          addListener: (listener: (message: unknown, sender: unknown) => unknown) => {
            fake.runtime.onMessage.addListener(listener as (...args: unknown[]) => void);
          },
        },
      },
    };
    const listeners: Array<(message: unknown, sender: unknown) => unknown> = [];
    (backgroundApi.runtime.onMessage as { addListener: (l: (m: unknown, s: unknown) => unknown) => void }).addListener = (l) => {
      listeners.push(l);
    };
    (globalThis as unknown as { browser?: unknown }).browser = backgroundApi;
    vi.resetModules();
    await import("../src/shells/firefox/background");
    delete (globalThis as unknown as { browser?: unknown }).browser;
    const dispatch = async (message: unknown, sender: { url?: string; tab?: { id?: number }; id?: string }) => {
      state.statusCalls += 1;
      const listener = listeners[0];
      if (!listener) throw new Error("no listener registered");
      const result = listener(message, sender);
      return result instanceof Promise ? result : Promise.resolve(result);
    };
    return { dispatch, fake, popupMessages, statusResponse };
  }

  it("accepts a moz-extension popup sender via runtime.getURL and rejects web/tab senders", async () => {
    const { dispatch } = await loadFirefoxBackground();
    const popupUrl = "moz-extension://11111111-2222-3333-4444-555555555555/popup.html";
    const accepted = await dispatch(
      { type: "POPUP_GET_STATUS" },
      { id: "browser-extension@akort.dev", url: popupUrl },
    );
    expect(accepted).toMatchObject({ browser: "firefox", host_name: "dev.akort.browser_host" });
    expect(accepted).not.toBeUndefined();

    const web = await dispatch(
      { type: "POPUP_GET_STATUS" },
      { id: "browser-extension@akort.dev", url: "https://example.com/popup.html" },
    );
    expect(web).toBeUndefined();

    const tab = await dispatch(
      { type: "POPUP_GET_STATUS" },
      { id: "browser-extension@akort.dev", url: popupUrl, tab: { id: 3 } },
    );
    expect(tab).toBeUndefined();

    const wrongId = await dispatch(
      { type: "POPUP_GET_STATUS" },
      { id: "other-extension", url: popupUrl },
    );
    expect(wrongId).toBeUndefined();
  });
});

describe("runPageSource (#4/F374)", () => {
  afterEach(() => {
    vi.useRealTimers();
    delete (globalThis as { __akortSideEffect?: unknown }).__akortSideEffect;
  });

  it.each([
    ["chrome", chromeRunPageSource],
    ["firefox", firefoxRunPageSource],
  ] as const)("%s: returns bare expressions and statement block results", async (_kind, runPageSource) => {
    const abortEventName = `__akort_stop_expr_${Math.random().toString(36).slice(2)}`;
    expect(await runPageSource("40 + 2", abortEventName)).toBe(42);
    expect(await runPageSource("(function () { return 'x'; })()", abortEventName)).toBe("x");
    expect(await runPageSource("const x = 1; return x + 2;", abortEventName)).toBe(3);
    expect(await runPageSource("const y = 5; return y * 2;", abortEventName)).toBe(10);
  });

  it.each([
    ["chrome", chromeRunPageSource],
    ["firefox", firefoxRunPageSource],
  ] as const)(
    "%s: abort event cancels pending scoped timers and aborts fetch AbortSignal without reading akortSignal",
    async (kind, runPageSource) => {
      vi.useFakeTimers();
      const originalFetch = globalThis.fetch;
      let capturedSignal: AbortSignal | undefined;
      const fetchMock = ((_input: unknown, init?: RequestInit) => {
        capturedSignal = init?.signal ?? undefined;
        return new Promise(() => undefined);
      }) as typeof fetch;
      globalThis.fetch = fetchMock;
      try {
        const abortEventName = `__akort_stop_abort_${kind}_${Math.random().toString(36).slice(2)}`;
        const source = `
          setTimeout(() => { globalThis.__akortSideEffect = true; }, 10);
          fetch("https://example.com/slow").catch(() => undefined);
          await new Promise(() => {});
        `;
        const run = runPageSource(source, abortEventName);
        await drainMicrotasks();
        expect(capturedSignal).toBeDefined();
        expect(capturedSignal?.aborted).toBe(false);
        expect((globalThis as { __akortSideEffect?: unknown }).__akortSideEffect).toBeUndefined();

        window.dispatchEvent(new CustomEvent(abortEventName));
        await expect(run).rejects.toMatchObject({ name: "AbortError" });
        expect(capturedSignal?.aborted).toBe(true);

        await vi.advanceTimersByTimeAsync(100);
        expect((globalThis as { __akortSideEffect?: unknown }).__akortSideEffect).toBeUndefined();
      } finally {
        globalThis.fetch = originalFetch;
      }
    },
  );

  it("cancels a pending scoped interval on abort", async () => {
    vi.useFakeTimers();
    const abortEventName = `__akort_stop_interval_${Math.random().toString(36).slice(2)}`;
    const sideEffect = () => (globalThis as { __akortSideEffect?: number }).__akortSideEffect ?? 0;
    const run = chromeRunPageSource(
      `setInterval(() => { globalThis.__akortSideEffect = (globalThis.__akortSideEffect ?? 0) + 1; }, 5); await new Promise(() => {});`,
      abortEventName,
    );
    await drainMicrotasks();
    await vi.advanceTimersByTimeAsync(12);
    expect(sideEffect()).toBeGreaterThan(0);
    window.dispatchEvent(new CustomEvent(abortEventName));
    await expect(run).rejects.toMatchObject({ name: "AbortError" });
    const afterAbort = sideEffect();
    await vi.advanceTimersByTimeAsync(100);
    expect(sideEffect()).toBe(afterAbort);
  });

  it.each([
    ["chrome", chromeRunPageSource],
    ["firefox", firefoxRunPageSource],
  ] as const)(
    "%s: docStop after runPageSource settled cancels leftover timers and aborts leftover fetch (#4/F374)",
    async (kind, runPageSource) => {
      vi.useFakeTimers();
      const originalFetch = globalThis.fetch;
      let capturedSignal: AbortSignal | undefined;
      globalThis.fetch = ((_input: unknown, init?: RequestInit) => {
        capturedSignal = init?.signal ?? undefined;
        return new Promise(() => undefined);
      }) as typeof fetch;
      const sideEffect = () => (globalThis as { __akortSideEffect?: unknown }).__akortSideEffect;
      try {
        const abortEventName = `__akort_stop_post_${kind}_${Math.random().toString(36).slice(2)}`;
        const docStopEventName = `__akort_stop_doc_${kind}_${Math.random().toString(36).slice(2)}`;
        const source = `
          setTimeout(() => { globalThis.__akortSideEffect = true; }, 25);
          fetch("https://example.com/slow").catch(() => undefined);
          return "done";
        `;
        await expect(runPageSource(source, abortEventName, docStopEventName)).resolves.toBe("done");
        expect(capturedSignal).toBeDefined();
        expect(capturedSignal?.aborted).toBe(false);
        expect(sideEffect()).toBeUndefined();

        window.dispatchEvent(new CustomEvent(docStopEventName));
        expect(capturedSignal?.aborted).toBe(true);
        await vi.advanceTimersByTimeAsync(50);
        expect(sideEffect()).toBeUndefined();
      } finally {
        globalThis.fetch = originalFetch;
      }
    },
  );

  it.each([
    ["chrome", chromeRunPageSource],
    ["firefox", firefoxRunPageSource],
  ] as const)(
    "%s: detaches Stop listeners once timer-only scripts finish naturally (#4/F374)",
    async (kind, runPageSource) => {
      vi.useFakeTimers();
      const originalAdd = window.addEventListener.bind(window);
      const originalRemove = window.removeEventListener.bind(window);
      const active = new Map<string, Set<unknown>>();
      const addSpy = vi.spyOn(window, "addEventListener").mockImplementation(((
        type: string,
        listener: EventListenerOrEventListenerObject,
        options?: boolean | AddEventListenerOptions,
      ) => {
        const set = active.get(type) ?? new Set<unknown>();
        set.add(listener);
        active.set(type, set);
        originalAdd(type, listener, options);
      }) as typeof window.addEventListener);
      const removeSpy = vi.spyOn(window, "removeEventListener").mockImplementation(((
        type: string,
        listener: EventListenerOrEventListenerObject,
        options?: boolean | EventListenerOptions,
      ) => {
        active.get(type)?.delete(listener);
        originalRemove(type, listener, options);
      }) as typeof window.removeEventListener);
      try {
        const abortEventName = `__akort_stop_idle_timer_${kind}_${Math.random().toString(36).slice(2)}`;
        const bindingStopEvent = `__akort_stop_binding_${kind}_${Math.random().toString(36).slice(2)}`;
        const source = `
          setTimeout(() => { globalThis.__akortSideEffect = true; }, 25);
          return "done";
        `;
        await expect(runPageSource(source, abortEventName, bindingStopEvent)).resolves.toBe("done");
        // Timer still pending after settlement keeps Stop alive.
        expect(active.get(abortEventName)?.size ?? 0).toBe(1);
        expect(active.get(bindingStopEvent)?.size ?? 0).toBe(1);
        await vi.advanceTimersByTimeAsync(50);
        expect((globalThis as { __akortSideEffect?: unknown }).__akortSideEffect).toBe(true);
        expect(active.get(abortEventName)?.size ?? 0).toBe(0);
        expect(active.get(bindingStopEvent)?.size ?? 0).toBe(0);
      } finally {
        addSpy.mockRestore();
        removeSpy.mockRestore();
      }
    },
  );

  it.each([
    ["chrome", chromeRunPageSource],
    ["firefox", firefoxRunPageSource],
  ] as const)(
    "%s: keeps Stop alive after fetch headers resolve, aborts post-settlement, and detaches on pagehide (#4/F374)",
    async (kind, runPageSource) => {
      const originalFetch = globalThis.fetch;
      const originalAdd = window.addEventListener.bind(window);
      const originalRemove = window.removeEventListener.bind(window);
      const active = new Map<string, Set<unknown>>();
      const addSpy = vi.spyOn(window, "addEventListener").mockImplementation(((
        type: string,
        listener: EventListenerOrEventListenerObject,
        options?: boolean | AddEventListenerOptions,
      ) => {
        const set = active.get(type) ?? new Set<unknown>();
        set.add(listener);
        active.set(type, set);
        originalAdd(type, listener, options);
      }) as typeof window.addEventListener);
      const removeSpy = vi.spyOn(window, "removeEventListener").mockImplementation(((
        type: string,
        listener: EventListenerOrEventListenerObject,
        options?: boolean | EventListenerOptions,
      ) => {
        active.get(type)?.delete(listener);
        originalRemove(type, listener, options);
      }) as typeof window.removeEventListener);
      let capturedSignal: AbortSignal | undefined;
      globalThis.fetch = ((_input: unknown, init?: RequestInit) => {
        capturedSignal = init?.signal ?? undefined;
        return Promise.resolve({ ok: true });
      }) as typeof fetch;
      try {
        const abortEventName = `__akort_stop_fetch_${kind}_${Math.random().toString(36).slice(2)}`;
        const bindingStopEvent = `__akort_stop_binding_${kind}_${Math.random().toString(36).slice(2)}`;
        const source = `await fetch("https://example.com/quick"); return "done";`;
        await expect(runPageSource(source, abortEventName, bindingStopEvent)).resolves.toBe("done");
        expect(capturedSignal).toBeDefined();
        expect(capturedSignal?.aborted).toBe(false);
        expect(active.get(abortEventName)?.size ?? 0).toBe(1);
        expect(active.get(bindingStopEvent)?.size ?? 0).toBe(1);

        // Stop after headers + settlement still aborts the captured fetch signal.
        window.dispatchEvent(new CustomEvent(bindingStopEvent));
        expect(capturedSignal?.aborted).toBe(true);
        expect(active.get(abortEventName)?.size ?? 0).toBe(0);
        expect(active.get(bindingStopEvent)?.size ?? 0).toBe(0);

        // pagehide aborts a fresh script's fetch immediately, cancels its pending timer, and detaches listeners (#4/F374, F507).
        const secondAbort = `__akort_stop_ph_${kind}_${Math.random().toString(36).slice(2)}`;
        const secondBinding = `__akort_stop_binding_ph_${kind}_${Math.random().toString(36).slice(2)}`;
        let secondSignal: AbortSignal | undefined;
        globalThis.fetch = ((_input: unknown, init?: RequestInit) => {
          secondSignal = init?.signal ?? undefined;
          return Promise.resolve({ ok: true });
        }) as typeof fetch;
        await expect(runPageSource(source, secondAbort, secondBinding)).resolves.toBe("done");
        expect(active.get(secondAbort)?.size ?? 0).toBe(1);
        expect(active.get(secondBinding)?.size ?? 0).toBe(1);
        window.dispatchEvent(new Event("pagehide"));
        expect(secondSignal?.aborted).toBe(true);
        expect(active.get(secondAbort)?.size ?? 0).toBe(0);
        expect(active.get(secondBinding)?.size ?? 0).toBe(0);
        expect(active.get("pagehide")?.size ?? 0).toBe(0);
        window.dispatchEvent(new CustomEvent(secondBinding));
        expect(secondSignal?.aborted).toBe(true);

        // pagehide cancels a pending timer scheduled after settlement so bfcache cannot resume work.
        vi.useFakeTimers();
        const timerAbort = `__akort_stop_ph_timer_${kind}_${Math.random().toString(36).slice(2)}`;
        const timerBinding = `__akort_stop_binding_ph_timer_${kind}_${Math.random().toString(36).slice(2)}`;
        const timerSideEffect = `__akort_ph_side_effect_${kind}_${Math.random().toString(36).slice(2)}`;
        (globalThis as Record<string, unknown>)[timerSideEffect] = false;
        const timerSource = `setTimeout(() => { globalThis[${JSON.stringify(timerSideEffect)}] = true; }, 25); return "done";`;
        await expect(runPageSource(timerSource, timerAbort, timerBinding)).resolves.toBe("done");
        expect((globalThis as Record<string, unknown>)[timerSideEffect]).toBe(false);
        window.dispatchEvent(new Event("pagehide"));
        await vi.advanceTimersByTimeAsync(50);
        expect((globalThis as Record<string, unknown>)[timerSideEffect]).toBe(false);
        expect(active.get(timerAbort)?.size ?? 0).toBe(0);
        expect(active.get(timerBinding)?.size ?? 0).toBe(0);
        delete (globalThis as Record<string, unknown>)[timerSideEffect];
      } finally {
        addSpy.mockRestore();
        removeSpy.mockRestore();
        globalThis.fetch = originalFetch;
      }
    },
  );

  it.each([
    ["chrome", chromeRunPageSource],
    ["firefox", firefoxRunPageSource],
  ] as const)(
    "%s: per-binding stop event cancels only its own script and leaves another binding running (F498)",
    async (kind, runPageSource) => {
      vi.useFakeTimers();
      const originalFetch = globalThis.fetch;
      const signals = new Map<string, AbortSignal>();
      globalThis.fetch = ((input: unknown, init?: RequestInit) => {
        signals.set(String(input), init?.signal ?? new AbortController().signal);
        return new Promise(() => undefined);
      }) as typeof fetch;
      const b1Abort = `__akort_stop_b1_${kind}_${Math.random().toString(36).slice(2)}`;
      const b2Abort = `__akort_stop_b2_${kind}_${Math.random().toString(36).slice(2)}`;
      const timers = { b1: 0, b2: 0 };
      (globalThis as { __akortBindingTimers?: typeof timers }).__akortBindingTimers = timers;
      try {
        const run1 = runPageSource(
          `setTimeout(() => { globalThis.__akortBindingTimers.b1 += 1; }, 10); fetch("https://example.com/b1").catch(() => undefined); await new Promise(() => {});`,
          b1Abort,
          "__akort_stop_binding_b1",
        );
        const run2 = runPageSource(
          `setTimeout(() => { globalThis.__akortBindingTimers.b2 += 1; }, 10); fetch("https://example.com/b2").catch(() => undefined); await new Promise(() => {});`,
          b2Abort,
          "__akort_stop_binding_b2",
        );
        await drainMicrotasks();
        const b1Signal = signals.get("https://example.com/b1");
        const b2Signal = signals.get("https://example.com/b2");
        expect(b1Signal).toBeDefined();
        expect(b2Signal).toBeDefined();

        window.dispatchEvent(new CustomEvent("__akort_stop_binding_b1"));
        await expect(run1).rejects.toMatchObject({ name: "AbortError" });
        expect(b1Signal?.aborted).toBe(true);
        expect(b2Signal?.aborted).toBe(false);

        await vi.advanceTimersByTimeAsync(50);
        expect(timers.b1).toBe(0);
        expect(timers.b2).toBe(1);
        expect(b2Signal?.aborted).toBe(false);

        window.dispatchEvent(new CustomEvent("__akort_stop_binding_b2"));
        await expect(run2).rejects.toMatchObject({ name: "AbortError" });
        expect(b2Signal?.aborted).toBe(true);
      } finally {
        delete (globalThis as { __akortBindingTimers?: unknown }).__akortBindingTimers;
        globalThis.fetch = originalFetch;
      }
    },
  );
});

describe("content script hardening", () => {
  type Listener = (raw: unknown, sender?: unknown, sendResponse?: (response: unknown) => void) => unknown;

  async function loadContentScript(globby: "firefox" | "chrome") {
    const sent: Array<{ args: unknown[]; messages: unknown[] }> = [];
    const runtimeListeners: Listener[] = [];
    const sendMessage = (...args: unknown[]) => {
      sent.push({ args, messages: [args[0]] });
      return Promise.resolve({ ok: true });
    };
    const runtime = {
      sendMessage,
      onMessage: {
        addListener: (listener: Listener) => {
          runtimeListeners.push(listener);
        },
      },
    };
    const globalScope = globalThis as unknown as { browser?: unknown; chrome?: unknown };
    if (globby === "firefox") globalScope.browser = { runtime };
    else globalScope.chrome = { runtime };
    vi.resetModules();
    const mod = await import("../src/content/content-script");
    return { mod, sent, runtimeListeners };
  }

  async function dispatchContentRequest(
    listeners: Listener[],
    request: unknown,
  ): Promise<unknown> {
    const listener = listeners[0];
    if (!listener) throw new Error("no content script listener");
    const response = await listener(request);
    return response;
  }

  afterEach(() => {
    history.replaceState(null, "", "/");
    const globalScope = globalThis as unknown as { browser?: unknown; chrome?: unknown };
    delete globalScope.browser;
    delete globalScope.chrome;
  });

  it("sends Firefox runtime messages with exactly one argument", async () => {
    const { sent } = await loadContentScript("firefox");
    expect(sent.length).toBeGreaterThanOrEqual(1);
    for (const call of sent) {
      expect(call.args.length).toBe(1);
    }
    expect(sent[0]?.messages[0]).toMatchObject({ type: "CONTENT_READY" });
  });

  it("supports multiple concurrent bindings and acknowledges STOP_BANNER_SHOW with document_token", async () => {
    history.replaceState(null, "", "/");
    const { mod, sent, runtimeListeners } = await loadContentScript("firefox");
    const b1 = { ...binding, binding_id: "b1", origin: "http://localhost:3000" };
    const b2 = { ...binding, binding_id: "b2", origin: "http://localhost:3000" };
    const ack1 = await dispatchContentRequest(runtimeListeners, { type: "STOP_BANNER_SHOW", binding: b1 });
    expect(ack1).toMatchObject({ type: "STOP_BANNER_ACK", binding_id: "b1", origin: "http://localhost:3000" });
    const ack2 = await dispatchContentRequest(runtimeListeners, { type: "STOP_BANNER_SHOW", binding: b2 });
    expect(ack2).toMatchObject({ type: "STOP_BANNER_ACK", binding_id: "b2" });
    expect((ack1 as { document_token?: string }).document_token).toBeTruthy();
    expect((ack1 as { document_token?: string }).document_token).toBe((ack2 as { document_token?: string }).document_token);

    // Both bindings are active: hiding one keeps the banner mounted for the other.
    await mod.handleContentRequest({ type: "STOP_BANNER_HIDE", binding_id: "b1" });
    const resultForB2 = await mod.handleContentRequest({
      type: "TOOL_EXEC",
      call_id: "c1",
      tool: "get_page_text",
      arguments: {},
      binding: b2,
    });
    expect(resultForB2).toMatchObject({ type: "TOOL_RESULT", call_id: "c1" });
    const resultForB1 = await mod.handleContentRequest({
      type: "TOOL_EXEC",
      call_id: "c2",
      tool: "get_page_text",
      arguments: {},
      binding: b1,
    });
    expect(resultForB1).toMatchObject({ type: "TOOL_ERROR", code: "not_bound" });
    await mod.handleContentRequest({ type: "STOP_BANNER_HIDE", binding_id: "b2" });
    void sent;
  });

  it("captures password sensitivity before dispatching input/change events (F383)", async () => {
    history.replaceState(null, "", "/");
    const { mod, runtimeListeners } = await loadContentScript("firefox");
    document.body.innerHTML = '<input id="pw" type="password" />';
    const localBinding = { ...binding, binding_id: "pw-bind", origin: "http://localhost:3000" };
    await dispatchContentRequest(runtimeListeners, { type: "STOP_BANNER_SHOW", binding: localBinding });
    const input = document.getElementById("pw") as HTMLInputElement;
    input.addEventListener("input", () => {
      // Page script downgrades the field type during the event.
      input.type = "text";
    });
    const result = await mod.handleContentRequest({
      type: "TOOL_EXEC",
      call_id: "pw-call",
      tool: "form_input",
      arguments: { selector: "#pw", value: "hunter2" },
      binding: localBinding,
    });
    expect(result).toMatchObject({ type: "TOOL_RESULT", call_id: "pw-call" });
    const payload = result as { result?: { type?: string; value?: string } };
    expect(payload.result?.type).toBe("password");
    expect(payload.result?.value).toBe(REDACTED_VALUE);
    expect(input.value).toBe("hunter2");
    await mod.handleContentRequest({ type: "STOP_BANNER_HIDE", binding_id: localBinding.binding_id });
  });

  it("emits a bounded CONSOLE_ENTRY only while bound (F384)", async () => {
    history.replaceState(null, "", "/");
    const { mod, runtimeListeners, sent } = await loadContentScript("firefox");
    console.log("before-bind");
    const before = sent.length;
    expect(sent.slice(before - 1, before).some((c) => (c.messages[0] as { type?: string }).type === "CONSOLE_ENTRY")).toBe(false);
    const consoleBinding = { ...binding, binding_id: "console-bind", origin: "http://localhost:3000" };
    await dispatchContentRequest(runtimeListeners, { type: "STOP_BANNER_SHOW", binding: consoleBinding });
    const huge = "z".repeat(5000);
    console.warn(huge);
    const entries = sent
      .map((c) => c.messages[0] as { type?: string; entry?: { level?: string; text?: string; document_id?: string } })
      .filter((m) => m.type === "CONSOLE_ENTRY");
    expect(entries.length).toBeGreaterThanOrEqual(1);
    const entry = entries.at(-1)?.entry;
    expect(entry?.level).toBe("warn");
    expect(entry?.document_id).toBe(binding.document_id);
    expect((entry?.text ?? "").length).toBeLessThanOrEqual(2048);
    await mod.handleContentRequest({ type: "STOP_BANNER_HIDE", binding_id: consoleBinding.binding_id });
  });

  it("rejects TOOL_EXEC with identity_mismatch before mutating the DOM on expected_document_token mismatch (#6/F373)", async () => {
    history.replaceState(null, "", "/");
    const { mod, runtimeListeners } = await loadContentScript("firefox");
    document.body.innerHTML = '<input id="field" type="text" value="original" />';
    const tokenBinding = { ...binding, binding_id: "token-bind", origin: "http://localhost:3000" };
    const ack = await dispatchContentRequest(runtimeListeners, { type: "STOP_BANNER_SHOW", binding: tokenBinding });
    const expectedToken = (ack as { document_token: string }).document_token;
    expect(expectedToken).toBeTruthy();

    const mismatch = await mod.handleContentRequest({
      type: "TOOL_EXEC",
      call_id: "bad-token",
      tool: "form_input",
      arguments: { selector: "#field", value: "mutated" },
      binding: tokenBinding,
      expected_document_token: "wrong-token",
    });
    expect(mismatch).toMatchObject({ type: "TOOL_ERROR", call_id: "bad-token", code: "identity_mismatch" });
    expect((document.getElementById("field") as HTMLInputElement).value).toBe("original");

    const ok = await mod.handleContentRequest({
      type: "TOOL_EXEC",
      call_id: "right-token",
      tool: "form_input",
      arguments: { selector: "#field", value: "updated" },
      binding: tokenBinding,
      expected_document_token: expectedToken,
    });
    expect(ok).toMatchObject({ type: "TOOL_RESULT", call_id: "right-token" });
    expect((document.getElementById("field") as HTMLInputElement).value).toBe("updated");
    await mod.handleContentRequest({ type: "STOP_BANNER_HIDE", binding_id: tokenBinding.binding_id });
  });

  it("rejects STOP_BANNER_SHOW and TOOL_EXEC with a mismatched expected_document_token (#6/F373)", async () => {
    history.replaceState(null, "", "/");
    const { mod, runtimeListeners } = await loadContentScript("firefox");
    const tokenBinding = { ...binding, binding_id: "show-token-bind", origin: "http://localhost:3000" };
    const rejectedShow = await dispatchContentRequest(runtimeListeners, {
      type: "STOP_BANNER_SHOW",
      binding: tokenBinding,
      expected_document_token: "mismatched-token",
    });
    expect(rejectedShow).toBeNull();
    expect(document.querySelector("[data-akort-banner]")).toBeNull();
    const notBound = await mod.handleContentRequest({
      type: "TOOL_EXEC",
      call_id: "not-shown",
      tool: "get_page_text",
      arguments: {},
      binding: tokenBinding,
    });
    expect(notBound).toMatchObject({ type: "TOOL_ERROR", code: "not_bound" });
  });

  it("rejects TOOL_EXEC with tool_unavailable when the Stop banner is not mounted/active (#6/F373)", async () => {
    history.replaceState(null, "", "/");
    const { mod, runtimeListeners } = await loadContentScript("firefox");
    const bannerBinding = { ...binding, binding_id: "banner-bind", origin: "http://localhost:3000" };
    await dispatchContentRequest(runtimeListeners, { type: "STOP_BANNER_SHOW", binding: bannerBinding });
    const host = document.querySelector<HTMLElement>("[data-akort-banner]");
    expect(host).not.toBeNull();
    host!.remove();
    const result = await mod.handleContentRequest({
      type: "TOOL_EXEC",
      call_id: "no-banner",
      tool: "get_page_text",
      arguments: {},
      binding: bannerBinding,
    });
    expect(result).toMatchObject({ type: "TOOL_ERROR", call_id: "no-banner", code: "tool_unavailable" });
    await mod.handleContentRequest({ type: "STOP_BANNER_HIDE", binding_id: bannerBinding.binding_id });
  });

  it("forwards MAIN-world __akort_console_<channelToken> CustomEvent logs and cleans up listeners on hide/stop (#11/F384)", async () => {
    history.replaceState(null, "", "/");
    const { mod, runtimeListeners, sent } = await loadContentScript("firefox");
    const consoleBinding = { ...binding, binding_id: "bridge-bind", origin: "http://localhost:3000" };
    await dispatchContentRequest(runtimeListeners, {
      type: "STOP_BANNER_SHOW",
      binding: consoleBinding,
      console_channel_token: "chan-1",
    });
    const entries = () =>
      sent
        .map((c) => c.messages[0] as { type?: string; entry?: { level?: string; text?: string; document_id?: string; origin?: string; timestamp_ms?: number } })
        .filter((m) => m.type === "CONSOLE_ENTRY");

    window.dispatchEvent(
      new CustomEvent("__akort_console_chan-1", {
        detail: { level: "error", text: "from-main-world", timestamp_ms: 4242 },
      }),
    );
    const forwarded = entries();
    expect(forwarded).toHaveLength(1);
    expect(forwarded[0]?.entry).toMatchObject({
      level: "error",
      text: "from-main-world",
      timestamp_ms: 4242,
      document_id: consoleBinding.document_id,
      origin: "http://localhost:3000",
    });

    // Firefox Xray-safe JSON-string detail must parse identically.
    window.dispatchEvent(
      new CustomEvent("__akort_console_chan-1", {
        detail: JSON.stringify({ level: "log", text: "json-string-detail", timestamp_ms: 4300 }),
      }),
    );
    expect(entries()).toHaveLength(2);
    expect(entries()[1]?.entry).toMatchObject({
      level: "log",
      text: "json-string-detail",
      timestamp_ms: 4300,
      document_id: consoleBinding.document_id,
      origin: "http://localhost:3000",
    });

    // Unrelated channel names and malformed details are ignored.
    window.dispatchEvent(
      new CustomEvent("__akort_console_other", { detail: { level: "log", text: "wrong-channel", timestamp_ms: 1 } }),
    );
    window.dispatchEvent(new CustomEvent("__akort_console_chan-1", { detail: { level: "bogus", text: "bad-level" } }));
    window.dispatchEvent(new CustomEvent("__akort_console_chan-1", { detail: "not-json" }));
    expect(entries()).toHaveLength(2);

    await mod.handleContentRequest({ type: "STOP_BANNER_HIDE", binding_id: consoleBinding.binding_id });
    window.dispatchEvent(
      new CustomEvent("__akort_console_chan-1", {
        detail: { level: "error", text: "after-hide", timestamp_ms: 5000 },
      }),
    );
    expect(entries()).toHaveLength(2);

    // Re-show with a new channel and stop via the banner click; listener must be removed too.
    await dispatchContentRequest(runtimeListeners, {
      type: "STOP_BANNER_SHOW",
      binding: consoleBinding,
      console_channel_token: "chan-2",
    });
    window.dispatchEvent(
      new CustomEvent("__akort_console_chan-2", { detail: { level: "warn", text: "chan-2-msg", timestamp_ms: 6000 } }),
    );
    expect(entries().map((e) => e.entry?.text)).toEqual(["from-main-world", "json-string-detail", "chan-2-msg"]);
    await mod.handleContentRequest({ type: "STOP_BANNER_HIDE", binding_id: consoleBinding.binding_id });
    window.dispatchEvent(
      new CustomEvent("__akort_console_chan-2", { detail: { level: "warn", text: "after-hide-2", timestamp_ms: 7000 } }),
    );
    expect(entries().map((e) => e.entry?.text)).toEqual(["from-main-world", "json-string-detail", "chan-2-msg"]);

    // Listener is actually detached from window on hide and on Stop, not only ignored.
    const originalAttachShadow = Element.prototype.attachShadow;
    const attachShadowSpy = vi
      .spyOn(Element.prototype, "attachShadow")
      .mockImplementation(function (this: Element, init: ShadowRootInit) {
        return originalAttachShadow.call(this, { ...init, mode: "open" });
      });
    const removeSpy = vi.spyOn(window, "removeEventListener");
    try {
      await dispatchContentRequest(runtimeListeners, {
        type: "STOP_BANNER_SHOW",
        binding: consoleBinding,
        console_channel_token: "chan-3",
      });
      await mod.handleContentRequest({ type: "STOP_BANNER_HIDE", binding_id: consoleBinding.binding_id });
      expect(removeSpy).toHaveBeenCalledWith("__akort_console_chan-3", expect.any(Function));

      await dispatchContentRequest(runtimeListeners, {
        type: "STOP_BANNER_SHOW",
        binding: consoleBinding,
        console_channel_token: "chan-4",
      });
      const stopButton = document
        .querySelector<HTMLElement>("[data-akort-banner]")
        ?.shadowRoot?.querySelector<HTMLButtonElement>('button[data-akort-stop="true"]');
      expect(stopButton).not.toBeNull();
      stopButton?.click();
      expect(removeSpy).toHaveBeenCalledWith("__akort_console_chan-4", expect.any(Function));
      window.dispatchEvent(
        new CustomEvent("__akort_console_chan-4", { detail: { level: "warn", text: "after-stop", timestamp_ms: 8000 } }),
      );
      expect(entries().map((e) => e.entry?.text)).toEqual(["from-main-world", "json-string-detail", "chan-2-msg"]);
    } finally {
      removeSpy.mockRestore();
      attachShadowSpy.mockRestore();
    }
  });

  it("reattaching the console bridge with a second channel delivers logs to the new channel without double-wrapping console.* (#11/F384)", async () => {
    history.replaceState(null, "", "/");
    const { mod, runtimeListeners, sent } = await loadContentScript("firefox");
    const consoleBinding = { ...binding, binding_id: "reattach-bind", origin: "http://localhost:3000" };
    await dispatchContentRequest(runtimeListeners, {
      type: "STOP_BANNER_SHOW",
      binding: consoleBinding,
      console_channel_token: "chan-first",
    });
    const entries = () =>
      sent
        .map((c) => c.messages[0] as { type?: string; entry?: { level?: string; text?: string } })
        .filter((m) => m.type === "CONSOLE_ENTRY");

    window.dispatchEvent(
      new CustomEvent("__akort_console_chan-first", {
        detail: JSON.stringify({ level: "log", text: "first-channel", timestamp_ms: 100 }),
      }),
    );
    expect(entries().map((e) => e.entry?.text)).toEqual(["first-channel"]);

    // Register a second channel for the same binding (simulating Stop + reattach).
    await dispatchContentRequest(runtimeListeners, {
      type: "STOP_BANNER_SHOW",
      binding: consoleBinding,
      console_channel_token: "chan-second",
    });
    window.dispatchEvent(
      new CustomEvent("__akort_console_chan-second", {
        detail: JSON.stringify({ level: "warn", text: "second-channel", timestamp_ms: 200 }),
      }),
    );
    expect(entries().map((e) => e.entry?.text)).toEqual(["first-channel", "second-channel"]);

    // The old channel listener is replaced and never receives logs again.
    const countAfterSecond = entries().length;
    window.dispatchEvent(
      new CustomEvent("__akort_console_chan-first", {
        detail: JSON.stringify({ level: "log", text: "stale-channel", timestamp_ms: 300 }),
      }),
    );
    expect(entries().length).toBe(countAfterSecond);

    // Console capture was installed exactly once: console.log forwards a single entry.
    const installs = sent.filter((c) => (c.messages[0] as { type?: string }).type === "CONSOLE_ENTRY").length;
    expect(installs).toBe(2);
    console.log("page-console-once");
    expect(entries().length).toBe(installs + 1);
    expect(entries().at(-1)?.entry).toMatchObject({ level: "log", text: "page-console-once" });

    await mod.handleContentRequest({ type: "STOP_BANNER_HIDE", binding_id: consoleBinding.binding_id });
  });
});

describe("popup UI (F377)", () => {
  async function loadPopup(status: unknown) {
    const html = readFileSync(join(process.cwd(), "src/popup/popup.html"), "utf8");
    document.documentElement.innerHTML = html.replace(/^[\s\S]*?<html[^>]*>/i, "").replace(/<\/html>[\s\S]*$/i, "");
    const sendMessage = vi.fn(() => Promise.resolve(status));
    const globalScope = globalThis as unknown as { chrome?: unknown; browser?: unknown };
    globalScope.chrome = { runtime: { sendMessage } };
    try {
      vi.resetModules();
      await import("../src/popup/popup");
      await drainMicrotasks();
    } finally {
      delete globalScope.chrome;
    }
    return { sendMessage };
  }

  const baseStatus = {
    connected: true,
    daemon_connected: true,
    browser: "chrome",
    extension_version: "0.1.0",
    host_name: "dev.akort.browser_host",
    bindings: [],
  };

  it("renders Detach tab for a user-attached but unbound active tab", async () => {
    await loadPopup({
      ...baseStatus,
      active_tab: {
        tab_id: "12",
        frame_id: "0",
        document_id: "doc-1",
        origin: "https://example.com",
        url: "https://example.com/page",
        title: "Example",
        attachment: "user_attached",
        bound: false,
      },
      bindings: [],
    });
    expect(document.getElementById("attachment-badge")?.textContent).toBe("User attached (idle)");
    expect(document.getElementById("toggle-attach-button")?.textContent).toBe("Detach tab");
  });

  it("renders Attach current tab for an unattached active tab", async () => {
    await loadPopup({
      ...baseStatus,
      active_tab: {
        tab_id: "12",
        frame_id: "0",
        document_id: "doc-1",
        origin: "https://example.com",
        url: "https://example.com/page",
        title: "Example",
        attachment: null,
        bound: false,
      },
      bindings: [],
    });
    expect(document.getElementById("toggle-attach-button")?.textContent).toBe("Attach current tab");
  });
});

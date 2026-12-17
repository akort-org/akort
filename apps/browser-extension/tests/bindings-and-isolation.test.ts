// SPDX-License-Identifier: AGPL-3.0-only
import { beforeEach, describe, expect, it, vi } from "vitest";
import { BindingManager } from "../src/core/bindings";
import { NativeMessagingClient } from "../src/core/native-client";
import type { LiveTabIdentity, NativePort } from "../src/core/platform";
import {
  AKORT_TAB_GROUP_COLOR_HEX,
  AKORT_TAB_GROUP_TITLE,
  MAX_FRAME_BYTES,
  NATIVE_HOST_NAME,
  ProtocolError,
  type BindRequestBinding,
  type BindingIdentity,
  type ErrorCode,
  type InvokeMessage,
  type ResultMessage,
} from "../src/core/protocol";
import { TabGroupManager, type TabGroupPlatform } from "../src/core/tab-group";

class FakeGroups implements TabGroupPlatform {
  nativeGroupSupported = true;
  readonly grouped = new Set<string>();
  ensureCalls: string[] = [];

  async ensureAkortTabGroup(tabId: string) {
    this.ensureCalls.push(tabId);
    if (this.nativeGroupSupported) this.grouped.add(tabId);
    return { groupId: "g-akort", nativeGroupSupported: this.nativeGroupSupported };
  }

  async isTabInAkortGroup(tabId: string) {
    return this.grouped.has(tabId);
  }
}

const identity = (overrides: Partial<BindingIdentity> = {}): BindingIdentity => ({
  binding_id: "b1",
  actor_id: "actor",
  mission_id: "mission",
  profile_id: "profile",
  tab_id: "12",
  frame_id: "0",
  document_id: "doc-1",
  origin: "https://example.com",
  attachment: "akort_tab_group",
  ...overrides,
});

const bindRequest = (): BindRequestBinding => {
  const { binding_id: _id, external_origin_approval: _approval, ...rest } = identity();
  return rest;
};

const liveOf = (binding: BindingIdentity, overrides: Partial<LiveTabIdentity> = {}): LiveTabIdentity => ({
  tab_id: binding.tab_id,
  frame_id: binding.frame_id,
  document_id: binding.document_id,
  origin: binding.origin,
  url: `${binding.origin}/page`,
  ...overrides,
});

async function expectCode(promise: Promise<unknown> | (() => unknown), code: ErrorCode): Promise<ProtocolError> {
  try {
    await (typeof promise === "function" ? promise() : promise);
  } catch (error) {
    expect(error).toBeInstanceOf(ProtocolError);
    expect((error as ProtocolError).code).toBe(code);
    return error as ProtocolError;
  }
  throw new Error(`expected ProtocolError(${code})`);
}

describe("TabGroupManager", () => {
  let platform: FakeGroups;
  let groups: TabGroupManager;

  beforeEach(() => {
    platform = new FakeGroups();
    groups = new TabGroupManager(platform);
  });

  it("uses the amber Akort tab group", () => {
    expect(AKORT_TAB_GROUP_TITLE).toBe("Akort");
    expect(AKORT_TAB_GROUP_COLOR_HEX).toBe("#E5A93B");
  });

  it("groups a tab through the platform and records it as managed", async () => {
    await groups.ensureTabInAkortGroup("12");
    expect(platform.ensureCalls).toEqual(["12"]);
    expect(groups.listManagedTabIds()).toEqual(["12"]);
    expect(await groups.getAttachment("12")).toBe("akort_tab_group");
  });

  it("revokes group membership the moment a tab is dragged out of the Akort group", async () => {
    await groups.ensureTabInAkortGroup("12");
    platform.grouped.delete("12");
    expect(await groups.getAttachment("12")).toBeNull();
    expect(groups.listManagedTabIds()).toEqual([]);
    platform.grouped.add("12");
    expect(await groups.getAttachment("12")).toBeNull();
  });

  it("still isolates tabs when native groups are unsupported", async () => {
    platform.nativeGroupSupported = false;
    await groups.ensureTabInAkortGroup("12");
    expect(await groups.getAttachment("12")).toBe("akort_tab_group");
    expect(await groups.getAttachment("13")).toBeNull();
  });

  it("rejects unattached tabs and supports explicit attach and detach", async () => {
    expect(await groups.getAttachment("40")).toBeNull();
    groups.attachUserTab("40");
    expect(await groups.getAttachment("40")).toBe("user_attached");
    groups.detachTab("40");
    expect(await groups.getAttachment("40")).toBeNull();
  });

  it("detach removes a tab from the managed group set too", async () => {
    await groups.ensureTabInAkortGroup("12");
    groups.detachTab("12");
    expect(groups.listManagedTabIds()).toEqual([]);
    expect(await groups.getAttachment("12")).toBeNull();
  });
});

describe("BindingManager", () => {
  let platform: FakeGroups;
  let groups: TabGroupManager;
  let bindings: BindingManager;
  const bound = identity();

  beforeEach(async () => {
    platform = new FakeGroups();
    groups = new TabGroupManager(platform);
    bindings = new BindingManager(groups);
    await groups.ensureTabInAkortGroup(bound.tab_id);
    await bindings.registerBinding(bound);
  });

  it("refuses to bind a tab that is neither grouped nor attached", async () => {
    await expectCode(bindings.registerBinding(identity({ binding_id: "b2", tab_id: "99" })), "not_bound");
  });

  it("refuses a bind whose declared attachment does not match the tab", async () => {
    await expectCode(bindings.registerBinding(identity({ binding_id: "b2", attachment: "user_attached" })), "not_bound");
  });

  it("refuses a bind with an invalid identity", async () => {
    await expectCode(bindings.registerBinding(identity({ binding_id: "b2", origin: "chrome://settings" })), "invalid_binding");
  });

  it("binds user-attached tabs and drops them once detached", async () => {
    groups.attachUserTab("40");
    const user = identity({ binding_id: "u1", tab_id: "40", attachment: "user_attached" });
    await bindings.registerBinding(user);
    await expect(bindings.verifyCallAccess(user, liveOf(user))).resolves.toMatchObject({ state: "active" });
    groups.detachTab("40");
    await expectCode(bindings.verifyCallAccess(user, liveOf(user)), "not_bound");
    expect(bindings.listActiveBindings().map((b) => b.binding_id)).toEqual(["b1"]);
  });

  it("grants access to an exactly matching call", async () => {
    const record = await bindings.verifyCallAccess(bound, liveOf(bound));
    expect(record.binding).toEqual(bound);
  });

  it("rejects unknown binding ids with not_bound", async () => {
    await expectCode(bindings.verifyCallAccess(identity({ binding_id: "nope" }), liveOf(bound)), "not_bound");
  });

  it.each(["actor_id", "mission_id", "profile_id", "tab_id", "frame_id", "document_id", "origin"] as const)(
    "rejects a call whose %s differs from the binding",
    async (field) => {
      const value = field === "origin" ? "https://evil.example" : `other-${field}`;
      await expectCode(bindings.verifyCallAccess(identity({ [field]: value }), liveOf(bound)), "identity_mismatch");
    },
  );

  it("rejects a call carrying a binding_id that belongs to a different identity", async () => {
    await groups.ensureTabInAkortGroup("13");
    const other = identity({ binding_id: "b2", tab_id: "13" });
    await bindings.registerBinding(other);
    await expectCode(bindings.verifyCallAccess({ ...bound, binding_id: "b2" }, liveOf(bound)), "identity_mismatch");
  });

  it.each([
    ["tab_id", { tab_id: "13" }],
    ["frame_id", { frame_id: "7" }],
    ["document_id", { document_id: "doc-2" }],
    ["origin", { origin: "https://evil.example" }],
  ] as const)("invalidates the binding when the live %s no longer matches", async (_field, change) => {
    await expectCode(bindings.verifyCallAccess(bound, liveOf(bound, change)), "identity_mismatch");
    await expectCode(bindings.verifyCallAccess(bound, liveOf(bound)), "identity_mismatch");
  });

  it("normalizes the live origin before comparing", async () => {
    await expect(bindings.verifyCallAccess(bound, liveOf(bound, { origin: "HTTPS://EXAMPLE.COM:443" }))).resolves.toBeDefined();
  });

  it("treats a missing live tab as a mismatch", async () => {
    await expectCode(bindings.verifyCallAccess(bound, null), "identity_mismatch");
  });

  it("revokes access when the tab is dragged out of the Akort group", async () => {
    platform.grouped.delete(bound.tab_id);
    await expectCode(bindings.verifyCallAccess(bound, liveOf(bound)), "not_bound");
    expect(bindings.listActiveBindings()).toEqual([]);
  });

  it("enforces denied external-origin approval and tracks approval updates", async () => {
    expect(bindings.updateApproval("b1", "denied")).toMatchObject({ external_origin_approval: "denied" });
    await expectCode(bindings.verifyCallAccess(bound, liveOf(bound)), "approval_denied");
    bindings.updateApproval("b1", "approved");
    await expect(bindings.verifyCallAccess(bound, liveOf(bound))).resolves.toBeDefined();
    expect(bindings.updateApproval("missing", "approved")).toBeNull();
  });

  describe("Stop", () => {
    it("aborts in-flight calls synchronously and blocks later calls with stopped", async () => {
      const first = bindings.beginCall("b1", "c1");
      const second = bindings.beginCall("b1", "c2");
      const stopped = bindings.stopBinding("b1");
      expect(stopped).toEqual(bound);
      expect(first.signal.aborted).toBe(true);
      expect(second.signal.aborted).toBe(true);
      expect((first.signal.reason as ProtocolError).code).toBe("stopped");
      await expectCode(bindings.verifyCallAccess(bound, liveOf(bound)), "stopped");
      await expectCode(() => bindings.beginCall("b1", "c3"), "stopped");
      expect(bindings.getBindingsForTab(bound.tab_id)).toEqual([]);
      expect(bindings.stopBinding("b1")).toBeNull();
    });

    it("never lets an aborted call resolve as ok, even if the page work finishes", async () => {
      let finish: (value: string) => void = () => undefined;
      const call = bindings.runCall("b1", "c1", () => new Promise<string>((resolve) => (finish = resolve)));
      bindings.stopBinding("b1");
      finish("ok");
      await expectCode(call, "stopped");
    });

    it("rejects a call whose page work resolves in the same tick as the stop", async () => {
      const call = bindings.runCall("b1", "c1", async () => {
        bindings.stopBinding("b1");
        return "ok";
      });
      await expectCode(call, "stopped");
    });

    it("cleans up in-flight bookkeeping when a call finishes normally", async () => {
      await expect(bindings.runCall("b1", "c1", async (signal) => (signal.aborted ? "aborted" : "done"))).resolves.toBe("done");
      const controller = bindings.beginCall("b1", "c1");
      bindings.endCall("b1", "c1");
      bindings.stopBinding("b1");
      expect(controller.signal.aborted).toBe(false);
    });

    it("stops every binding on a tab", async () => {
      const other = identity({ binding_id: "b2", frame_id: "3" });
      await bindings.registerBinding(other);
      const controller = bindings.beginCall("b2", "c1");
      expect(bindings.stopTab(bound.tab_id).map((b) => b.binding_id).sort()).toEqual(["b1", "b2"]);
      expect(controller.signal.aborted).toBe(true);
      expect(bindings.listActiveBindings()).toEqual([]);
    });
  });

  describe("tab lifecycle", () => {
    it("tab_changed on navigation invalidates the binding and aborts in-flight calls", async () => {
      const controller = bindings.beginCall("b1", "c1");
      const changes = await bindings.handleTabChanged(liveOf(bound, { document_id: "doc-2", origin: "https://next.example" }));
      expect(changes).toEqual([
        { previous: bound, postChange: { ...bound, document_id: "doc-2", origin: "https://next.example" } },
      ]);
      expect(controller.signal.aborted).toBe(true);
      expect((controller.signal.reason as ProtocolError).code).toBe("identity_mismatch");
      await expectCode(bindings.verifyCallAccess(bound, liveOf(bound)), "identity_mismatch");
      await expectCode(() => bindings.beginCall("b1", "c2"), "identity_mismatch");
    });

    it("tab_changed aborts synchronously, before the group check settles", () => {
      const controller = bindings.beginCall("b1", "c1");
      void bindings.handleTabChanged(liveOf(bound, { document_id: "doc-2" }));
      expect(controller.signal.aborted).toBe(true);
    });

    it("tab_changed with an unchanged identity keeps the binding", async () => {
      expect(await bindings.handleTabChanged(liveOf(bound, { url: "https://example.com/other#hash" }))).toEqual([]);
      expect(bindings.listActiveBindings()).toEqual([bound]);
    });

    it("tab_changed after leaving the Akort group invalidates the binding", async () => {
      platform.grouped.delete(bound.tab_id);
      const changes = await bindings.handleTabChanged(liveOf(bound));
      expect(changes).toEqual([{ previous: bound, postChange: bound }]);
      expect(bindings.listActiveBindings()).toEqual([]);
    });

    it("tab_changed to a non-web origin keeps a valid post-change identity", async () => {
      const [change] = await bindings.handleTabChanged(liveOf(bound, { document_id: "doc-2", origin: "chrome://newtab" }));
      expect(change?.postChange).toEqual({ ...bound, document_id: "doc-2" });
    });

    it("tab_closed revokes, aborts and detaches the tab", async () => {
      const controller = bindings.beginCall("b1", "c1");
      expect(bindings.handleTabClosed(bound.tab_id)).toEqual([bound]);
      expect(controller.signal.aborted).toBe(true);
      expect(groups.listManagedTabIds()).toEqual([]);
      expect(bindings.getBindingsForTab(bound.tab_id)).toEqual([]);
      await expectCode(bindings.verifyCallAccess(bound, liveOf(bound)), "not_bound");
      expect(bindings.handleTabClosed(bound.tab_id)).toEqual([]);
    });
  });
});

class FakePort implements NativePort {
  readonly sent: Record<string, unknown>[] = [];
  disconnected = false;
  #message = new Set<(msg: unknown) => void>();
  #disconnect = new Set<(error?: string) => void>();

  postMessage(msg: unknown) {
    if (this.disconnected) throw new Error("port closed");
    this.sent.push(JSON.parse(JSON.stringify(msg)) as Record<string, unknown>);
  }
  disconnect() {
    this.disconnected = true;
  }
  onMessage(cb: (msg: unknown) => void) {
    this.#message.add(cb);
    return () => this.#message.delete(cb);
  }
  onDisconnect(cb: (error?: string) => void) {
    this.#disconnect.add(cb);
    return () => this.#disconnect.delete(cb);
  }
  receive(msg: unknown) {
    for (const cb of this.#message) cb(msg);
  }
  hostDisconnect(error?: string) {
    this.disconnected = true;
    for (const cb of this.#disconnect) cb(error);
  }
  last() {
    return this.sent.at(-1);
  }
}

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

describe("NativeMessagingClient", () => {
  let port: FakePort;
  let hostNames: string[];
  const platform = {
    browser: "chrome" as const,
    extensionVersion: "1.2.3",
    connectNative: (hostName: string) => {
      hostNames.push(hostName);
      port = new FakePort();
      return port;
    },
  };

  beforeEach(() => {
    hostNames = [];
  });

  async function connected(options: ConstructorParameters<typeof NativeMessagingClient>[1] = {}) {
    const client = new NativeMessagingClient(platform, options);
    const hello = client.connect();
    port.receive({ v: 1, id: "1", type: "hello", host_version: "0.1.0", protocol_version: 1, daemon_connected: true });
    await hello;
    return client;
  }

  it("connects only through native messaging and completes the hello handshake", async () => {
    const client = new NativeMessagingClient(platform);
    expect(client.isConnected()).toBe(false);
    const hello = client.connect();
    expect(hostNames).toEqual([NATIVE_HOST_NAME]);
    expect(port.sent).toEqual([{ v: 1, id: "1", type: "hello", extension_version: "1.2.3", browser: "chrome" }]);
    port.receive({ v: 1, id: "1", type: "hello", host_version: "0.1.0", protocol_version: 1, daemon_connected: false });
    await expect(hello).resolves.toMatchObject({ host_version: "0.1.0", daemon_connected: false });
    expect(client.isConnected()).toBe(true);
    expect(client.isDaemonConnected()).toBe(false);
  });

  it("gates bind, unbind and invoke before hello completes", async () => {
    const client = new NativeMessagingClient(platform);
    await expectCode(client.sendBind(bindRequest()), "daemon_unavailable");
    void client.connect();
    await expectCode(client.sendUnbind("b1"), "daemon_unavailable");
    await expectCode(client.sendInvoke("c1", "navigate", { url: "https://example.com" }, identity()), "daemon_unavailable");
    expect(port.sent.map((m) => m.type)).toEqual(["hello"]);
  });

  it("fails the handshake on a host error frame", async () => {
    const client = new NativeMessagingClient(platform);
    const hello = client.connect();
    port.receive({ v: 1, id: "1", type: "error", code: "unsupported_version", message: "nope" });
    await expectCode(hello, "unsupported_version");
    expect(client.isConnected()).toBe(false);
  });

  it("correlates bind and unbind replies", async () => {
    const client = await connected();
    const bind = client.sendBind(bindRequest());
    expect(port.last()).toMatchObject({ v: 1, id: "2", type: "bind" });
    const unbind = client.sendUnbind("b1");
    expect(port.last()).toEqual({ v: 1, id: "3", type: "unbind", binding_id: "b1" });
    port.receive({ v: 1, id: "3", type: "error", code: "not_bound", message: "gone" });
    port.receive({ v: 1, id: "2", type: "result", outcome: "ok", receipt: { binding_id: "b9" } });
    await expect(bind).resolves.toMatchObject({ outcome: "ok", receipt: { binding_id: "b9" } });
    await expectCode(unbind, "not_bound");
  });

  it("sends invoke and resolves its result", async () => {
    const client = await connected();
    const call = client.sendInvoke("c1", "navigate", { url: "https://example.com/x" }, identity());
    expect(port.last()).toMatchObject({ id: "2", type: "invoke", call_id: "c1", tool: "navigate" });
    port.receive({ v: 1, id: "2", type: "result", call_id: "c1", outcome: "ok", result: { done: true }, binding: identity() });
    await expect(call).resolves.toMatchObject({ outcome: "ok", result: { done: true } });
  });

  it("rejects outbound frames over 1 MiB before posting", async () => {
    const client = await connected();
    const huge = "x".repeat(MAX_FRAME_BYTES);
    await expectCode(client.sendInvoke("c1", "form_input", { value: huge }, identity()), "frame_too_large");
    const multibyte = "é".repeat(MAX_FRAME_BYTES / 2);
    await expectCode(client.sendInvoke("c2", "form_input", { value: multibyte }, identity()), "frame_too_large");
    expect(port.sent.map((m) => m.type)).toEqual(["hello"]);
  });

  it("dispatches host invokes and echoes id, call_id and binding", async () => {
    const onInvoke = vi.fn(async (msg: InvokeMessage): Promise<ResultMessage> => ({
      v: 1,
      type: "result",
      outcome: "ok",
      result: { text: `read ${msg.tool}` },
    }));
    await connected({ onInvoke });
    const invoke = { v: 1, id: "h1", type: "invoke", call_id: "hc1", tool: "get_page_text", arguments: {}, binding: identity() };
    port.receive(invoke);
    await flush();
    expect(onInvoke).toHaveBeenCalledOnce();
    expect(port.last()).toEqual({
      v: 1,
      id: "h1",
      type: "result",
      call_id: "hc1",
      outcome: "ok",
      result: { text: "read get_page_text" },
      binding: identity(),
    });
  });

  it("turns a thrown invoke handler error into an error frame", async () => {
    await connected({
      onInvoke: async () => {
        throw new ProtocolError("stopped", "user pressed stop");
      },
    });
    port.receive({ v: 1, id: "h1", type: "invoke", call_id: "hc1", tool: "find", arguments: {}, binding: identity() });
    await flush();
    expect(port.last()).toEqual({ v: 1, id: "h1", type: "error", code: "stopped", message: "user pressed stop", binding: identity() });
  });

  it("replies tool_unavailable when no invoke handler is registered", async () => {
    await connected();
    port.receive({ v: 1, id: "h1", type: "invoke", call_id: "hc1", tool: "find", arguments: {}, binding: identity() });
    await flush();
    expect(port.last()).toMatchObject({ id: "h1", type: "error", code: "tool_unavailable" });
  });

  it("unwinds host stop requests and acknowledges them", async () => {
    const onHostStop = vi.fn();
    await connected({ onHostStop });
    port.receive({ v: 1, id: "s1", type: "stop", binding: identity() });
    expect(onHostStop).toHaveBeenCalledWith({ v: 1, id: "s1", type: "stop", binding: identity() });
    expect(port.last()).toEqual({ v: 1, id: "s1", type: "result", outcome: "ok", stopped: true, binding: identity() });
    port.receive({ v: 1, type: "stop", binding: identity() });
    expect(port.last()).toEqual({ v: 1, id: null, type: "result", outcome: "ok", stopped: true, binding: identity() });
  });

  it("routes host events", async () => {
    const onHostEvent = vi.fn();
    await connected({ onHostEvent });
    const event = { v: 1, type: "event", event: "approval_updated", binding: identity({ external_origin_approval: "approved" }) };
    port.receive(event);
    expect(onHostEvent).toHaveBeenCalledWith(event);
  });

  it("sends events and stops without waiting on the host", async () => {
    const client = await connected();
    client.sendEvent("tab_changed", identity({ document_id: "doc-2" }), { reason: "navigation" });
    expect(port.last()).toEqual({
      v: 1,
      type: "event",
      event: "tab_changed",
      binding: identity({ document_id: "doc-2" }),
      detail: { reason: "navigation" },
    });
    const ack = client.sendStop(identity());
    expect(port.last()).toEqual({ v: 1, id: "2", type: "stop", binding: identity() });
    port.receive({ v: 1, id: "2", type: "result", outcome: "ok", stopped: true, binding: identity() });
    await expect(ack).resolves.toMatchObject({ stopped: true });
  });

  it("answers malformed host frames with an error frame and reports them", async () => {
    const onProtocolError = vi.fn();
    await connected({ onProtocolError });
    port.receive({ v: 1, id: "z", type: "invoke", call_id: "c", tool: "teleport", arguments: {}, binding: identity() });
    expect(port.last()).toMatchObject({ v: 1, id: "z", type: "error", code: "tool_unavailable" });
    port.receive({ v: 2, type: "hello" });
    expect(port.last()).toMatchObject({ v: 1, type: "error", code: "unsupported_version" });
    expect(onProtocolError).toHaveBeenCalledTimes(2);
    const before = port.sent.length;
    port.receive({ v: 1, id: "nobody", type: "error", code: "internal", message: "late" });
    expect(port.sent.length).toBe(before);
    expect(onProtocolError).toHaveBeenCalledTimes(3);
  });

  it("rejects pending requests and notifies listeners when the host disconnects", async () => {
    const client = await connected();
    const onDisconnect = vi.fn();
    client.onDisconnect(onDisconnect);
    const bind = client.sendBind(bindRequest());
    port.hostDisconnect("Native host has exited.");
    await expectCode(bind, "daemon_unavailable");
    expect(onDisconnect).toHaveBeenCalledWith("Native host has exited.");
    expect(client.isConnected()).toBe(false);
    await expectCode(client.sendUnbind("b1"), "daemon_unavailable");
    expect(() => client.sendEvent("stopped", identity())).toThrow(ProtocolError);
  });

  it("disconnect closes the port, rejects pending calls and allows reconnecting", async () => {
    const client = await connected();
    const first = port;
    const unbind = client.sendUnbind("b1");
    client.disconnect();
    expect(first.disconnected).toBe(true);
    await expectCode(unbind, "daemon_unavailable");
    const hello = client.connect();
    expect(port).not.toBe(first);
    port.receive({ v: 1, id: port.sent[0]?.id, type: "hello", host_version: "0.1.0", protocol_version: 1, daemon_connected: true });
    await hello;
    expect(client.isDaemonConnected()).toBe(true);
  });
});

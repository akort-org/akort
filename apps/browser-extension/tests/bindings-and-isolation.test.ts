// SPDX-License-Identifier: AGPL-3.0-only
import { beforeEach, describe, expect, it, vi } from "vitest";
import { BindingManager, type TabChange } from "../src/core/bindings";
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
  groupId = "g-akort";
  readonly grouped = new Set<string>();
  readonly managedSets: string[][] = [];
  ensureCalls: string[] = [];

  async ensureAkortTabGroup(tabId: string) {
    this.ensureCalls.push(tabId);
    if (this.nativeGroupSupported) this.grouped.add(tabId);
    return { groupId: this.groupId, nativeGroupSupported: this.nativeGroupSupported };
  }

  async isTabInAkortGroup(tabId: string) {
    return this.grouped.has(tabId);
  }

  setManagedTabs(tabIds: ReadonlySet<string>) {
    this.managedSets.push([...tabIds].sort());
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

  it("tracks the exact Akort groupId and publishes managed tabs", async () => {
    expect(groups.getAkortGroupId()).toBeNull();
    platform.groupId = "group-77";
    await groups.ensureTabInAkortGroup("12");
    expect(groups.getAkortGroupId()).toBe("group-77");
    expect(platform.managedSets).toEqual([["12"]]);
    groups.attachUserTab("40");
    expect(platform.managedSets.at(-1)).toEqual(["12", "40"]);
    groups.detachTab("12");
    expect(platform.managedSets.at(-1)).toEqual(["40"]);
  });

  it("fails closed when native tab groups are unsupported instead of bypassing isolation", async () => {
    platform.nativeGroupSupported = false;
    const error = await expectCode(groups.ensureTabInAkortGroup("12"), "tool_unavailable");
    expect(error.message).toMatch(/native Akort tab groups/i);
    expect(groups.getAkortGroupId()).toBeNull();
    expect(groups.listManagedTabIds()).toEqual([]);
    expect(await groups.getAttachment("12")).toBeNull();
    expect(await groups.getAttachment("13")).toBeNull();
  });

  it("still allows explicit user attachment when native groups are unsupported", async () => {
    platform.nativeGroupSupported = false;
    groups.attachUserTab("40");
    expect(await groups.getAttachment("40")).toBe("user_attached");
    expect(await groups.getAttachment("41")).toBeNull();
    expect(groups.listManagedTabIds()).toEqual(["40"]);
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
  let invalidated: TabChange[];
  const bound = identity();

  beforeEach(async () => {
    platform = new FakeGroups();
    groups = new TabGroupManager(platform);
    invalidated = [];
    bindings = new BindingManager(groups, { onInvalidated: (change) => invalidated.push(change) });
    await groups.ensureTabInAkortGroup(bound.tab_id);
    await bindings.registerBinding(bound, liveOf(bound));
  });

  it("refuses to bind a tab that is neither grouped nor attached", async () => {
    const other = identity({ binding_id: "b2", tab_id: "99" });
    await expectCode(bindings.registerBinding(other, liveOf(other)), "not_bound");
  });

  it("refuses a bind whose declared attachment does not match the tab", async () => {
    const other = identity({ binding_id: "b2", attachment: "user_attached" });
    await expectCode(bindings.registerBinding(other, liveOf(other)), "not_bound");
  });

  it("refuses a bind with an invalid identity", async () => {
    const other = identity({ binding_id: "b2", origin: "chrome://settings" });
    await expectCode(bindings.registerBinding(other, liveOf(other)), "invalid_binding");
  });

  it("refuses a bind whose live identity does not match", async () => {
    const other = identity({ binding_id: "b3" });
    await expectCode(bindings.registerBinding(other, liveOf(other, { document_id: "doc-other" })), "identity_mismatch");
    await expectCode(bindings.registerBinding(other, liveOf(other, { origin: "https://evil.example" })), "identity_mismatch");
    const withToken = identity({ binding_id: "b4" });
    const record = await bindings.registerBinding(withToken, liveOf(withToken, { document_token: "tok" }));
    await expectCode(bindings.verifyCallAccess(withToken, liveOf(withToken, { document_token: "tok-other" })), "identity_mismatch");
    expect(record.documentToken).toBe("tok");
  });

  it("binds user-attached tabs and drops them once detached", async () => {
    groups.attachUserTab("40");
    const user = identity({ binding_id: "u1", tab_id: "40", attachment: "user_attached" });
    await bindings.registerBinding(user, liveOf(user));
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
    await bindings.registerBinding(other, liveOf(other));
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
    expect(bindings.updateApproval(bound, "denied")).toMatchObject({ external_origin_approval: "denied" });
    await expectCode(bindings.verifyCallAccess(bound, liveOf(bound)), "approval_denied");
    bindings.updateApproval(bound, "approved");
    await expect(bindings.verifyCallAccess(bound, liveOf(bound))).resolves.toBeDefined();
    expect(bindings.updateApproval({ ...bound, actor_id: "someone-else" }, "approved")).toBeNull();
    expect(bindings.updateApproval(identity({ binding_id: "missing" }), "approved")).toBeNull();
  });

  it("scopes approvedOrigins to the approved targetOrigin and clears them on pending/denied", async () => {
    const record = await bindings.verifyCallAccess(bound, liveOf(bound));
    expect([...record.approvedOrigins]).toEqual(["https://example.com"]);
    expect(bindings.updateApproval(bound, "approved", "https://external.example")?.external_origin_approval).toBe("approved");
    expect([...record.approvedOrigins].sort()).toEqual(["https://example.com", "https://external.example"]);
    expect(bindings.updateApproval(bound, "pending")?.external_origin_approval).toBe("pending");
    expect([...record.approvedOrigins]).toEqual(["https://example.com"]);
    bindings.updateApproval(bound, "approved", "https://external.example");
    expect(bindings.updateApproval(bound, "denied", "https://external.example")?.external_origin_approval).toBe("denied");
    expect([...record.approvedOrigins]).toEqual(["https://example.com"]);
    expect(() => bindings.updateApproval(bound, "approved", "not-an-origin")).toThrow(ProtocolError);
  });

  it("treats stored record.binding.external_origin_approval as authoritative over the incoming frame", async () => {
    bindings.updateApproval(bound, "denied");
    await expectCode(
      bindings.verifyCallAccess({ ...bound, external_origin_approval: "approved" }, liveOf(bound)),
      "approval_denied",
    );
    bindings.updateApproval(bound, "approved", "https://external.example");
    const call: BindingIdentity = { ...bound, external_origin_approval: "denied" };
    await expect(bindings.verifyCallAccess(call, liveOf(bound))).resolves.toMatchObject({
      binding: { external_origin_approval: "approved" },
    });
  });

  it("verifyCallAccess live-drift invalidates the binding and fires onInvalidated", async () => {
    const drifted = liveOf(bound, { document_id: "doc-2", origin: "https://next.example" });
    await expectCode(bindings.verifyCallAccess(bound, drifted), "identity_mismatch");
    expect(invalidated).toEqual([
      { previous: bound, postChange: { ...bound, document_id: "doc-2", origin: "https://next.example" } },
    ]);
    await expectCode(bindings.verifyCallAccess(bound, liveOf(bound)), "identity_mismatch");
    expect(invalidated).toHaveLength(1);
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
      await bindings.registerBinding(other, liveOf(other));
      const controller = bindings.beginCall("b2", "c1");
      expect(bindings.stopTab(bound.tab_id).map((b) => b.binding_id).sort()).toEqual(["b1", "b2"]);
      expect(controller.signal.aborted).toBe(true);
      expect(bindings.listActiveBindings()).toEqual([]);
    });
  });

  describe("pending binds", () => {
    it("cancels a pending bind when the tab is stopped before it completes", () => {
      const token = bindings.beginPendingBind("12");
      expect(bindings.isPendingBindCancelled("12", token)).toBe(false);
      bindings.stopTab("12");
      expect(bindings.isPendingBindCancelled("12", token)).toBe(true);
      const otherToken = bindings.beginPendingBind("12");
      expect(bindings.isPendingBindCancelled("12", otherToken)).toBe(false);
    });

    it("cancels every pending bind on stopAll", () => {
      const first = bindings.beginPendingBind("12");
      const second = bindings.beginPendingBind("13");
      bindings.stopAll();
      expect(bindings.isPendingBindCancelled("12", first)).toBe(true);
      expect(bindings.isPendingBindCancelled("13", second)).toBe(true);
    });

    it("treats unknown or mismatched tokens as cancelled and ends normally", () => {
      const token = bindings.beginPendingBind("12");
      expect(bindings.isPendingBindCancelled("13", token)).toBe(true);
      expect(bindings.isPendingBindCancelled("12", 9999)).toBe(true);
      bindings.endPendingBind("12", token);
      expect(bindings.isPendingBindCancelled("12", token)).toBe(true);
      expect(bindings.isPendingBindCancelled("12", 4242)).toBe(true);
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

    it("scopes subframe navigation to that frame only; top-frame navigation clears all frames", async () => {
      await groups.ensureTabInAkortGroup(bound.tab_id);
      const frame7 = identity({ binding_id: "f7", frame_id: "7" });
      const frame8 = identity({ binding_id: "f8", frame_id: "8" });
      await bindings.registerBinding(frame7, liveOf(frame7));
      await bindings.registerBinding(frame8, liveOf(frame8));

      const subframeChanges = await bindings.handleTabChanged(liveOf(frame7, { document_id: "doc-f7-2" }));
      expect(subframeChanges.map((c) => c.previous.binding_id)).toEqual(["f7"]);
      expect(bindings.listActiveBindings().map((b) => b.binding_id).sort()).toEqual(["b1", "f8"]);
      await expectCode(bindings.verifyCallAccess(frame7, liveOf(frame7)), "identity_mismatch");
      await expect(bindings.verifyCallAccess(bound, liveOf(bound))).resolves.toBeDefined();
      await expect(bindings.verifyCallAccess(frame8, liveOf(frame8))).resolves.toBeDefined();

      await bindings.registerBinding(frame7, liveOf(frame7));
      const topChanges = await bindings.handleTabChanged(liveOf(bound, { document_id: "doc-top-2" }));
      expect(topChanges.map((c) => c.previous.binding_id).sort()).toEqual(["b1", "f7", "f8"]);
      expect(bindings.listActiveBindings()).toEqual([]);
    });

    it("does not abort a self-triggered navigate during tab_changed; settles the change on clear", async () => {
      bindings.markNavigationInFlight("b1", "nav-call");
      const controller = bindings.beginCall("b1", "nav-call");
      const otherCall = bindings.beginCall("b1", "other-call");
      const changes = await bindings.handleTabChanged(liveOf(bound, { document_id: "doc-2", origin: "https://next.example" }));
      expect(changes).toEqual([]);
      expect(controller.signal.aborted).toBe(false);
      expect(otherCall.signal.aborted).toBe(true);
      expect((otherCall.signal.reason as ProtocolError).code).toBe("identity_mismatch");
      await expectCode(() => bindings.beginCall("b1", "late-call"), "identity_mismatch");

      const settled = bindings.clearNavigationInFlight("b1", "nav-call");
      expect(settled).toEqual({
        previous: bound,
        postChange: { ...bound, document_id: "doc-2", origin: "https://next.example" },
      });
      expect(bindings.listActiveBindings()).toEqual([]);
      expect(bindings.clearNavigationInFlight("b1", "nav-call")).toBeNull();
    });

    it("stopTab aborts an in-flight navigate immediately", async () => {
      bindings.markNavigationInFlight("b1", "nav-call");
      const stopCall = bindings.beginCall("b1", "nav-call");
      const changes = await bindings.handleTabChanged(liveOf(bound, { document_id: "doc-2" }));
      expect(changes).toEqual([]);
      bindings.stopTab(bound.tab_id);
      expect(stopCall.signal.aborted).toBe(true);
      expect((stopCall.signal.reason as ProtocolError).code).toBe("stopped");
      expect(bindings.clearNavigationInFlight("b1", "nav-call")).toBeNull();
      expect(bindings.listActiveBindings()).toEqual([]);
    });
  });

  describe("clearNavigationInFlight", () => {
    it("returns null when navigation settles on the same committed document with no deferral", () => {
      bindings.markNavigationInFlight("b1", "nav-call");
      expect(bindings.clearNavigationInFlight("b1", "nav-call", liveOf(bound, { url: "https://example.com/other" }))).toBeNull();
      expect(bindings.listActiveBindings()).toEqual([bound]);
      // Also returns null when committedLive is omitted and no deferred change exists.
      bindings.markNavigationInFlight("b1", "nav-call-2");
      expect(bindings.clearNavigationInFlight("b1", "nav-call-2")).toBeNull();
      expect(bindings.listActiveBindings()).toEqual([bound]);
    });

    it("correlates against committedLive and returns the TabChange for the real committed document", async () => {
      bindings.markNavigationInFlight("b1", "nav-call");
      const deferred = await bindings.handleTabChanged(liveOf(bound, { document_id: "doc-2", origin: "https://next.example" }));
      expect(deferred).toEqual([]);
      // committedLive is a different document than what was deferred; the real committed doc wins.
      const settled = bindings.clearNavigationInFlight(
        "b1",
        "nav-call",
        liveOf(bound, { document_id: "doc-real", origin: "https://real.example" }),
      );
      expect(settled).toEqual({
        previous: bound,
        postChange: { ...bound, document_id: "doc-real", origin: "https://real.example" },
      });
      expect(bindings.listActiveBindings()).toEqual([]);
    });

    it("returns a change for a committedLive document even when no tab_changed was deferred", async () => {
      bindings.markNavigationInFlight("b1", "nav-call");
      const committed = liveOf(bound, { document_id: "doc-3", origin: "https://committed.example" });
      const settled = bindings.clearNavigationInFlight("b1", "nav-call", committed);
      expect(settled).toEqual({
        previous: bound,
        postChange: { ...bound, document_id: "doc-3", origin: "https://committed.example" },
      });
      expect(bindings.listActiveBindings()).toEqual([]);
      await expectCode(() => bindings.beginCall("b1", "after"), "identity_mismatch");
    });
  });

  describe("revokeHostChangedBinding", () => {
    it("revokes by stable ownership tuple even when document_id and origin changed", () => {
      const controller = bindings.beginCall("b1", "c1");
      const changed = { ...bound, document_id: "doc-9", origin: "https://changed.example", frame_id: "4" };
      const revoked = bindings.revokeHostChangedBinding(changed);
      expect(revoked).toEqual(bound);
      expect(controller.signal.aborted).toBe(true);
      expect((controller.signal.reason as ProtocolError).code).toBe("identity_mismatch");
      expect(bindings.listActiveBindings()).toEqual([]);
      expect(bindings.revokeHostChangedBinding(changed)).toBeNull();
    });

    it("ignores a postChange with mismatched ownership", () => {
      const controller = bindings.beginCall("b1", "c1");
      for (const mismatch of [
        { actor_id: "other-actor" },
        { mission_id: "other-mission" },
        { profile_id: "other-profile" },
        { tab_id: "99" },
      ]) {
        expect(bindings.revokeHostChangedBinding({ ...bound, document_id: "doc-2", ...mismatch })).toBeNull();
      }
      expect(controller.signal.aborted).toBe(false);
      expect(bindings.listActiveBindings()).toEqual([bound]);
      expect(bindings.revokeHostChangedBinding({ ...bound, binding_id: "missing" })).toBeNull();
    });

    it("revokes only once and returns null for a stopped or unknown binding", () => {
      expect(bindings.revokeHostChangedBinding(bound)).toEqual(bound);
      expect(bindings.revokeHostChangedBinding(bound)).toBeNull();
      bindings.stopBinding("b1");
      expect(bindings.revokeHostChangedBinding(bound)).toBeNull();
    });
  });

  describe("setDocumentToken", () => {
    it("pins the first token once and rejects a conflicting token", () => {
      expect(bindings.getRecord("b1")?.documentToken).toBeUndefined();
      expect(bindings.setDocumentToken("b1", "tok-1")).toBe(true);
      expect(bindings.getRecord("b1")?.documentToken).toBe("tok-1");
      expect(bindings.setDocumentToken("b1", "tok-1")).toBe(true);
      expect(bindings.setDocumentToken("b1", "tok-2")).toBe(false);
      expect(bindings.getRecord("b1")?.documentToken).toBe("tok-1");
      expect(bindings.setDocumentToken("missing", "tok-1")).toBe(false);
      bindings.stopBinding("b1");
      expect(bindings.setDocumentToken("b1", "tok-1")).toBe(false);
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

async function flushMicrotasks(): Promise<void> {
  for (let index = 0; index < 10; index += 1) await Promise.resolve();
}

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
    await flushMicrotasks();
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
    await flushMicrotasks();
    expect(port.last()).toEqual({ v: 1, id: "h1", type: "error", code: "stopped", message: "user pressed stop", binding: identity() });
  });

  it("replies tool_unavailable when no invoke handler is registered", async () => {
    await connected();
    port.receive({ v: 1, id: "h1", type: "invoke", call_id: "hc1", tool: "find", arguments: {}, binding: identity() });
    await flushMicrotasks();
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

  it("rejects host invoke, stop and event frames before hello completes", async () => {
    const onInvoke = vi.fn();
    const onHostStop = vi.fn();
    const onHostEvent = vi.fn();
    const onProtocolError = vi.fn();
    const client = new NativeMessagingClient(platform, { onInvoke, onHostStop, onHostEvent, onProtocolError });
    const hello = client.connect();
    const before = port.sent.length;

    port.receive({ v: 1, id: "h1", type: "invoke", call_id: "hc1", tool: "find", arguments: {}, binding: identity() });
    expect(onInvoke).not.toHaveBeenCalled();
    expect(port.last()).toMatchObject({ v: 1, id: "h1", type: "error", code: "not_bound" });

    const countAfterInvoke = port.sent.length;
    port.receive({ v: 1, id: "s1", type: "stop", binding: identity() });
    expect(onHostStop).not.toHaveBeenCalled();
    expect(port.sent.length).toBe(countAfterInvoke);

    const eventCountAfterStop = port.sent.length;
    port.receive({ v: 1, type: "event", event: "stopped", binding: identity() });
    expect(onHostEvent).not.toHaveBeenCalled();
    expect(port.sent.length).toBe(eventCountAfterStop);
    expect(port.sent.length).toBe(before + 1);
    expect(onProtocolError).toHaveBeenCalledTimes(3);

    port.receive({ v: 1, id: "1", type: "hello", host_version: "0.1.0", protocol_version: 1, daemon_connected: true });
    await expect(hello).resolves.toMatchObject({ host_version: "0.1.0" });
  });

  it("sends a frame_too_large error frame when an invoke reply exceeds 1 MiB", async () => {
    const onProtocolError = vi.fn();
    await connected({
      onInvoke: async () => ({ v: 1, type: "result", outcome: "ok", result: { blob: "x".repeat(MAX_FRAME_BYTES) } }),
      onProtocolError,
    });
    port.receive({ v: 1, id: "h1", type: "invoke", call_id: "hc1", tool: "get_page_text", arguments: {}, binding: identity() });
    await flushMicrotasks();
    expect(port.last()).toMatchObject({
      v: 1,
      id: "h1",
      type: "error",
      code: "frame_too_large",
      binding: identity(),
    });
    expect(onProtocolError).toHaveBeenCalledWith(expect.objectContaining({ code: "frame_too_large" }));
  });

  it("rejects an invoke reply whose call_id or binding does not echo the request", async () => {
    const client = await connected();
    const wrongCall = client.sendInvoke("c1", "navigate", { url: "https://example.com" }, identity());
    port.receive({ v: 1, id: "2", type: "result", call_id: "other", outcome: "ok", result: { ok: true }, binding: identity() });
    await expectCode(wrongCall, "identity_mismatch");

    const wrongBinding = client.sendInvoke("c2", "navigate", { url: "https://example.com" }, identity());
    port.receive({
      v: 1, id: "3", type: "result", call_id: "c2", outcome: "ok", result: { ok: true }, binding: identity({ document_id: "doc-other" }),
    });
    await expectCode(wrongBinding, "identity_mismatch");

    const omittedBinding = client.sendInvoke("c3", "navigate", { url: "https://example.com" }, identity());
    port.receive({ v: 1, id: "4", type: "result", call_id: "c3", outcome: "ok", result: { ok: true } });
    await expectCode(omittedBinding, "identity_mismatch");
  });

  it("converts a revoked result reply to a stopped error via shouldSendReply", async () => {
    let allow = false;
    await connected({
      onInvoke: async () => ({ v: 1, type: "result", outcome: "ok", result: { text: "late" } }),
      shouldSendReply: () => allow,
    });
    port.receive({ v: 1, id: "h1", type: "invoke", call_id: "hc1", tool: "get_page_text", arguments: {}, binding: identity() });
    await flushMicrotasks();
    expect(port.last()).toEqual({
      v: 1,
      id: "h1",
      type: "error",
      code: "stopped",
      message: "binding was revoked before the result was sent",
      binding: identity(),
    });

    allow = true;
    port.receive({ v: 1, id: "h2", type: "invoke", call_id: "hc2", tool: "get_page_text", arguments: {}, binding: identity() });
    await flushMicrotasks();
    expect(port.last()).toMatchObject({ v: 1, id: "h2", type: "result", outcome: "ok", result: { text: "late" } });
  });
});

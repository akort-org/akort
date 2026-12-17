// SPDX-License-Identifier: AGPL-3.0-only
import { BindingManager, type BindingRecord, type TabChange } from "./bindings";
import { NativeMessagingClient } from "./native-client";
import type { BrowserPlatform, ConsoleEntry, ContentToolRequest, LiveTabIdentity } from "./platform";
import {
  ERROR_CODES,
  NATIVE_HOST_NAME,
  ProtocolError,
  bindingIdentitiesEqual,
  extractBoundIdFromResult,
  validateOrigin,
  type BindRequestBinding,
  type BindingIdentity,
  type BrowserKind,
  type BrowserTool,
  type ErrorCode,
  type ErrorMessage,
  type EventMessage,
  type ExternalOriginApproval,
  type InvokeMessage,
  type JsonObject,
  type ResultMessage,
  type StopMessage,
} from "./protocol";
import { TabGroupManager } from "./tab-group";
import { ToolDispatcher, type ToolDispatchResult } from "./tools";

export interface PopupStatusSnapshot {
  connected: boolean;
  daemon_connected: boolean;
  browser: BrowserKind;
  extension_version: string;
  host_name: string;
  active_tab: LiveTabIdentity | null;
  bindings: BindingIdentity[];
}

export type PopupRequest =
  | { type: "POPUP_GET_STATUS" }
  | { type: "POPUP_ATTACH_ACTIVE_TAB" }
  | { type: "POPUP_DETACH_TAB"; tab_id: string }
  | { type: "POPUP_STOP_TAB"; tab_id: string }
  | { type: "POPUP_STOP_ALL" }
  | { type: "POPUP_RECONNECT" };

export type PopupResponse =
  | PopupStatusSnapshot
  | { ok: true; tab_id: string; bound: boolean; binding_id?: string; error?: string }
  | { ok: true; stopped_count: number }
  | { ok: true }
  | { ok: false; error: string };

const APPROVALS: readonly ExternalOriginApproval[] = ["not_required", "pending", "approved", "denied"];

const CONTENT_TOOLS: readonly BrowserTool[] = [
  "read_page",
  "find",
  "get_page_text",
  "computer",
  "form_input",
  "upload_image",
];

// Page-side tools run only while the in-tab Stop banner is mounted and acknowledged.
const BANNER_REQUIRED_TOOLS: readonly BrowserTool[] = [...CONTENT_TOOLS, "javascript_tool"];

// Bootstrap tools run before any binding exists; every other tool needs a verified registered binding.
const BOOTSTRAP_TOOLS: readonly BrowserTool[] = ["tabs_context", "tabs_create"];

const BANNER_ACK_TIMEOUT_MS = 5_000;

const USER_ATTACHED_ACTOR = "owner";
const USER_ATTACHED_MISSION = "user-attached";

const BIND_TUPLE_KEYS = [
  "actor_id",
  "mission_id",
  "profile_id",
  "tab_id",
  "frame_id",
  "document_id",
  "origin",
  "attachment",
] as const;

type BindTuple = Pick<BindingIdentity, Exclude<(typeof BIND_TUPLE_KEYS)[number], "attachment">> & {
  attachment: NonNullable<BindingIdentity["attachment"]>;
};

function liveOriginOf(live: LiveTabIdentity): string | null {
  try {
    return validateOrigin(live.origin);
  } catch {
    return null;
  }
}

function liveMatchesTuple(tuple: BindTuple, live: LiveTabIdentity | null): boolean {
  return (
    live !== null &&
    live.tab_id === tuple.tab_id &&
    live.frame_id === tuple.frame_id &&
    live.document_id === tuple.document_id &&
    liveOriginOf(live) === tuple.origin
  );
}

const callKey = (bindingId: string, callId: string) => `${bindingId}\0${callId}`;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function isPopupRequest(value: unknown): value is PopupRequest {
  if (!isRecord(value)) return false;
  switch (value.type) {
    case "POPUP_GET_STATUS":
    case "POPUP_ATTACH_ACTIVE_TAB":
    case "POPUP_STOP_ALL":
    case "POPUP_RECONNECT":
      return true;
    case "POPUP_DETACH_TAB":
    case "POPUP_STOP_TAB":
      return typeof value.tab_id === "string" && value.tab_id.length > 0;
    default:
      return false;
  }
}

export type ContentScriptMessage =
  | { type: "STOP_CLICKED"; binding_id: string }
  | { type: "CONSOLE_ENTRY"; entry: ConsoleEntry }
  | { type: "CONTENT_READY" };

const CONSOLE_LEVELS: readonly ConsoleEntry["level"][] = ["log", "info", "warn", "error", "debug"];

function isConsoleEntry(value: unknown): value is ConsoleEntry {
  return (
    isRecord(value) &&
    typeof value.level === "string" &&
    (CONSOLE_LEVELS as readonly string[]).includes(value.level) &&
    typeof value.text === "string" &&
    typeof value.timestamp_ms === "number" &&
    Number.isFinite(value.timestamp_ms) &&
    typeof value.document_id === "string" &&
    typeof value.origin === "string"
  );
}

export function parseContentScriptMessage(value: unknown): ContentScriptMessage | null {
  if (!isRecord(value)) return null;
  if (value.type === "CONTENT_READY") return { type: "CONTENT_READY" };
  if (value.type === "STOP_CLICKED" && typeof value.binding_id === "string" && value.binding_id.length > 0) {
    return { type: "STOP_CLICKED", binding_id: value.binding_id };
  }
  if (value.type === "CONSOLE_ENTRY" && isConsoleEntry(value.entry)) {
    return { type: "CONSOLE_ENTRY", entry: value.entry };
  }
  return null;
}

function asApproval(value: unknown): ExternalOriginApproval | null {
  return typeof value === "string" && (APPROVALS as readonly string[]).includes(value)
    ? (value as ExternalOriginApproval)
    : null;
}

function asErrorCode(code: string): ErrorCode {
  return (ERROR_CODES as readonly string[]).includes(code) ? (code as ErrorCode) : "internal";
}

function asProtocolError(error: unknown): ProtocolError {
  return error instanceof ProtocolError
    ? error
    : new ProtocolError("internal", error instanceof Error ? error.message : String(error));
}

function errorMessageFor(msg: InvokeMessage, error: unknown): ErrorMessage {
  const failure = asProtocolError(error);
  return {
    v: 1,
    id: msg.id,
    type: "error",
    code: failure.code,
    message: failure.message,
    binding: msg.binding,
  };
}

function resultMessageFor(msg: InvokeMessage, result: ToolDispatchResult): ResultMessage {
  return { v: 1, id: msg.id, type: "result", call_id: msg.call_id, outcome: "ok", result: result.result, binding: msg.binding };
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export class ExtensionCoreRuntime {
  readonly #platform: BrowserPlatform;
  readonly #tabGroups: TabGroupManager;
  readonly #bindings: BindingManager;
  readonly #client: NativeMessagingClient;
  readonly #dispatcher: ToolDispatcher;
  readonly #inFlightContentCalls = new Map<string, Set<string>>();
  readonly #toolAbortSent = new Set<string>();
  // Binding id -> document token the in-tab Stop banner acknowledged.
  readonly #bannerAcks = new Map<string, string>();
  // Navigate calls that invalidated their own binding on success may still deliver that result.
  readonly #completedNavigations = new Set<string>();
  #subscriptions: Array<() => void> = [];
  #started = false;

  constructor(platform: BrowserPlatform) {
    this.#platform = platform;
    this.#tabGroups = new TabGroupManager(platform);
    this.#bindings = new BindingManager(this.#tabGroups, {
      onInvalidated: (change) => this.#reportTabChanges([change]),
    });
    this.#client = new NativeMessagingClient(platform, {
      onInvoke: (msg) => this.#handleInvoke(msg),
      onHostStop: (msg) => this.#handleHostStop(msg),
      onHostEvent: (msg) => this.#handleHostEvent(msg),
      shouldSendReply: (msg) => this.#mayDeliverResult(msg),
    });
    this.#dispatcher = new ToolDispatcher({
      platform,
      listManagedTabIds: () => this.#tabGroups.listManagedTabIds(),
      getTabAttachment: (tabId) => this.#tabGroups.getAttachment(tabId),
      ensureAkortTabGroup: (tabId) => this.#tabGroups.ensureTabInAkortGroup(tabId),
    });
  }

  start(): void {
    if (this.#started) return;
    this.#started = true;
    this.#subscriptions.push(
      this.#platform.onTabChanged((live) => {
        void this.#handleTabChanged(live);
      }),
      this.#platform.onTabClosed((tabId) => {
        this.#handleTabClosed(tabId);
      }),
      this.#platform.onStopRequested((tabId) => {
        this.stopTab(tabId);
      }),
      // A reconnect must never inherit grants issued over the previous connection.
      this.#client.onDisconnect(() => {
        this.#revokeAllLocally();
      }),
    );
    void this.reconnect().catch(() => undefined);
  }

  stop(): void {
    this.#started = false;
    for (const unsubscribe of this.#subscriptions.splice(0)) unsubscribe();
    this.stopAll();
    this.#client.disconnect();
  }

  async reconnect(): Promise<void> {
    this.#client.disconnect();
    await this.#client.connect();
  }

  // Binds a tab that is already in the Akort group or user-attached; binding never grants attachment.
  async bindTab(request: BindRequestBinding): Promise<BindingIdentity> {
    if (request.attachment === undefined) {
      throw new ProtocolError("invalid_binding", "bind must name the tab attachment", request);
    }
    const tuple: BindTuple = {
      actor_id: request.actor_id,
      mission_id: request.mission_id,
      profile_id: request.profile_id,
      tab_id: request.tab_id,
      frame_id: request.frame_id,
      document_id: request.document_id,
      origin: validateOrigin(request.origin),
      attachment: request.attachment,
    };
    if (tuple.profile_id !== this.#platform.profileId) {
      throw new ProtocolError("identity_mismatch", "bind profile does not match this browser profile", request);
    }
    const attachment = await this.#tabGroups.getAttachment(tuple.tab_id);
    if (attachment !== tuple.attachment) {
      throw new ProtocolError("not_bound", `tab ${tuple.tab_id} is not ${tuple.attachment}`, request);
    }
    const preLive = await this.#platform.getTabIdentity(tuple.tab_id, tuple.frame_id);
    if (!liveMatchesTuple(tuple, preLive)) {
      throw new ProtocolError("identity_mismatch", "bind does not match the live tab, frame, document or origin", request);
    }

    const epoch = this.#bindings.beginPendingBind(tuple.tab_id);
    try {
      const reply = await this.#client.sendBind({ ...tuple });
      if (reply.outcome === "error") {
        throw new ProtocolError(asErrorCode(reply.error.code), reply.error.message, request);
      }
      if (reply.outcome !== "ok") {
        throw new ProtocolError("internal", `unexpected bind outcome ${reply.outcome}`, request);
      }
      const bindingId = extractBoundIdFromResult(reply);
      if (bindingId === null) throw new ProtocolError("invalid_binding", "bind reply did not assign a binding_id", request);
      const binding: BindingIdentity = { ...tuple, binding_id: bindingId };
      const approval = reply.binding?.external_origin_approval;
      if (approval !== undefined) binding.external_origin_approval = approval;

      const echoed = reply.binding;
      if (echoed && BIND_TUPLE_KEYS.some((key) => echoed[key] !== undefined && echoed[key] !== tuple[key])) {
        void this.#client.sendUnbind(bindingId).catch(() => undefined);
        throw new ProtocolError("identity_mismatch", "bind reply does not match the requested tab identity", binding);
      }

      if (this.#bindings.isPendingBindCancelled(tuple.tab_id, epoch)) {
        this.#notifyHostStopped(binding);
        throw new ProtocolError("stopped", "tab was stopped while the bind was pending", binding);
      }
      const postLive = await this.#platform.getTabIdentity(tuple.tab_id, tuple.frame_id);
      if (this.#bindings.isPendingBindCancelled(tuple.tab_id, epoch)) {
        this.#notifyHostStopped(binding);
        throw new ProtocolError("stopped", "tab was stopped while the bind was pending", binding);
      }
      if (postLive === null || !liveMatchesTuple(tuple, postLive)) {
        this.#notifyHostStopped(binding);
        throw new ProtocolError("identity_mismatch", "tab navigated while the bind was pending", binding);
      }

      let record: BindingRecord;
      try {
        record = await this.#bindings.registerBinding(binding, postLive);
      } catch (error) {
        this.#notifyHostStopped(binding);
        throw error;
      }
      void this.#ensureBanner(record.binding, record.documentToken).catch(() => undefined);
      return record.binding;
    } finally {
      this.#bindings.endPendingBind(tuple.tab_id, epoch);
    }
  }

  async unbindTab(bindingId: string): Promise<void> {
    this.#stopOne(bindingId, false);
    await this.#client.sendUnbind(bindingId);
  }

  stopTab(tabId: string): BindingIdentity[] {
    const calls = this.#contentCallsFor(this.#bindings.getBindingsForTab(tabId));
    const stopped = this.#bindings.stopTab(tabId);
    this.#afterLocalRevoke(stopped, calls);
    for (const binding of stopped) this.#notifyHostStopped(binding);
    return stopped;
  }

  stopBinding(bindingId: string): BindingIdentity | null {
    return this.#stopOne(bindingId, true);
  }

  stopAll(): BindingIdentity[] {
    const calls = this.#contentCallsFor(this.#bindings.listActiveBindings());
    const stopped = this.#bindings.stopAll();
    this.#afterLocalRevoke(stopped, calls);
    for (const binding of stopped) this.#notifyHostStopped(binding);
    return stopped;
  }

  handleContentReady(tabId: string): void {
    for (const binding of this.#bindings.getBindingsForTab(tabId)) {
      this.#bannerAcks.delete(binding.binding_id);
      void this.#ensureBanner(binding, undefined).catch(() => undefined);
    }
  }

  async handlePopupMessage(msg: PopupRequest): Promise<PopupResponse> {
    switch (msg.type) {
      case "POPUP_GET_STATUS":
        return {
          connected: this.#client.isConnected(),
          daemon_connected: this.#client.isDaemonConnected(),
          browser: this.#platform.browser,
          extension_version: this.#platform.extensionVersion,
          host_name: NATIVE_HOST_NAME,
          active_tab: await this.#platform.getActiveTab(),
          bindings: this.#bindings.listActiveBindings(),
        };
      case "POPUP_ATTACH_ACTIVE_TAB":
        try {
          return await this.#attachActiveTab();
        } catch (error) {
          return { ok: false, error: errorText(error) };
        }
      case "POPUP_DETACH_TAB":
        try {
          this.stopTab(msg.tab_id);
          this.#tabGroups.detachTab(msg.tab_id);
          return { ok: true };
        } catch (error) {
          return { ok: false, error: errorText(error) };
        }
      case "POPUP_STOP_TAB":
        return { ok: true, stopped_count: this.stopTab(msg.tab_id).length };
      case "POPUP_STOP_ALL":
        return { ok: true, stopped_count: this.stopAll().length };
      case "POPUP_RECONNECT":
        try {
          await this.reconnect();
          return { ok: true };
        } catch (error) {
          return { ok: false, error: errorText(error) };
        }
    }
  }

  async #attachActiveTab(): Promise<PopupResponse> {
    const tab = await this.#platform.getActiveTab();
    if (!tab) return { ok: false, error: "No active tab" };
    this.#tabGroups.attachUserTab(tab.tab_id);
    if (!this.#client.isConnected()) return { ok: true, tab_id: tab.tab_id, bound: false };
    try {
      const binding = await this.bindTab({
        actor_id: USER_ATTACHED_ACTOR,
        mission_id: USER_ATTACHED_MISSION,
        profile_id: this.#platform.profileId,
        tab_id: tab.tab_id,
        frame_id: tab.frame_id,
        document_id: tab.document_id,
        origin: tab.origin,
        attachment: "user_attached",
      });
      return { ok: true, tab_id: tab.tab_id, bound: true, binding_id: binding.binding_id };
    } catch (error) {
      return { ok: true, tab_id: tab.tab_id, bound: false, error: errorText(error) };
    }
  }

  async #handleInvoke(msg: InvokeMessage): Promise<ResultMessage | ErrorMessage> {
    if (BOOTSTRAP_TOOLS.includes(msg.tool)) {
      try {
        return await this.#handleBootstrapInvoke(msg);
      } catch (error) {
        return errorMessageFor(msg, error);
      }
    }

    let record: BindingRecord;
    let documentToken: string | undefined;
    try {
      const live = await this.#platform.getTabIdentity(msg.binding.tab_id, msg.binding.frame_id);
      record = await this.#bindings.verifyCallAccess(msg.binding, live);
      if (BANNER_REQUIRED_TOOLS.includes(msg.tool)) documentToken = await this.#ensureBanner(record.binding, record.documentToken);
    } catch (error) {
      return errorMessageFor(msg, error);
    }

    const { binding, approvedOrigins } = record;
    const isNavigate = msg.tool === "navigate";
    const isContent = CONTENT_TOOLS.includes(msg.tool);
    const activeSignals: AbortSignal[] = [];
    const onAbort = () => this.#sendToolAbort(binding, msg.call_id);
    let navigating = false;
    try {
      if (isNavigate) {
        this.#bindings.markNavigationInFlight(binding.binding_id, msg.call_id);
        navigating = true;
      }
      const result = await this.#bindings.runCall(binding.binding_id, msg.call_id, async (signal) => {
        activeSignals.push(signal);
        const request = {
          call_id: msg.call_id,
          tool: msg.tool,
          arguments: msg.arguments,
          binding,
          approvedOrigins,
          ...(documentToken !== undefined ? { expectedDocumentToken: documentToken } : {}),
        };
        let outcome: ToolDispatchResult;
        if (isContent) {
          let calls = this.#inFlightContentCalls.get(binding.binding_id);
          if (!calls) this.#inFlightContentCalls.set(binding.binding_id, (calls = new Set()));
          calls.add(msg.call_id);
          signal.addEventListener("abort", onAbort, { once: true });
          try {
            outcome = await this.#dispatcher.dispatch(request, signal);
          } finally {
            calls.delete(msg.call_id);
            this.#toolAbortSent.delete(callKey(binding.binding_id, msg.call_id));
          }
        } else {
          outcome = await this.#dispatcher.dispatch(request, signal);
        }
        if (!this.#bindings.isCallActive(binding.binding_id, msg.call_id)) {
          throw new ProtocolError("stopped", "binding was revoked before the call completed", binding);
        }
        return outcome;
      });
      if (isNavigate) {
        navigating = false;
        this.#completedNavigations.add(callKey(binding.binding_id, msg.call_id));
        await this.#settleNavigation(binding, msg.call_id);
      }
      return resultMessageFor(msg, result);
    } catch (error) {
      return errorMessageFor(msg, error);
    } finally {
      if (navigating) await this.#settleNavigation(binding, msg.call_id).catch(() => undefined);
      for (const signal of activeSignals) signal.removeEventListener("abort", onAbort);
    }
  }

  // A navigate ends its binding when the document changed; the host must re-bind the new document.
  async #settleNavigation(binding: BindingIdentity, callId: string): Promise<void> {
    const change = this.#bindings.clearNavigationInFlight(binding.binding_id, callId);
    if (change !== null) {
      this.#reportTabChanges([change]);
      return;
    }
    const live = await this.#platform.getTabIdentity(binding.tab_id, binding.frame_id);
    if (live !== null) await this.#handleTabChanged(live);
  }

  async #handleBootstrapInvoke(msg: InvokeMessage): Promise<ResultMessage> {
    const signal = new AbortController().signal;
    const request = { call_id: msg.call_id, tool: msg.tool, arguments: msg.arguments, binding: msg.binding };
    if (msg.tool === "tabs_context") return resultMessageFor(msg, await this.#dispatcher.dispatch(request, signal));

    if (msg.binding.profile_id !== this.#platform.profileId) {
      throw new ProtocolError("identity_mismatch", "tabs_create profile does not match this browser profile", msg.binding);
    }
    const created = await this.#dispatcher.dispatch(request, signal);
    const tab = created.result as JsonObject;
    const tabId = String(tab.tab_id);
    const live = await this.#platform.getTabIdentity(tabId, "0");
    // A blank tab has no http(s) origin to bind yet; the host binds it after navigating.
    if (live === null || liveOriginOf(live) === null) return resultMessageFor(msg, created);
    try {
      const binding = await this.bindTab({
        actor_id: msg.binding.actor_id,
        mission_id: msg.binding.mission_id,
        profile_id: this.#platform.profileId,
        tab_id: live.tab_id,
        frame_id: live.frame_id,
        document_id: live.document_id,
        origin: live.origin,
        attachment: "akort_tab_group",
      });
      return resultMessageFor(msg, { outcome: "ok", result: { ...tab, binding_id: binding.binding_id, binding: { ...binding } } });
    } catch (error) {
      await this.#platform.closeTab(tabId).catch(() => undefined);
      throw error;
    }
  }

  #mayDeliverResult(msg: InvokeMessage): boolean {
    if (BOOTSTRAP_TOOLS.includes(msg.tool)) return true;
    if (this.#completedNavigations.delete(callKey(msg.binding.binding_id, msg.call_id))) return true;
    return this.#isActive(msg.binding);
  }

  // Mounts the Stop banner in the bound document and returns the document token it acknowledged.
  async #ensureBanner(binding: BindingIdentity, liveDocumentToken: string | undefined): Promise<string> {
    const known = this.#bannerAcks.get(binding.binding_id);
    if (known !== undefined) return known;
    const unavailable = () => new ProtocolError("tool_unavailable", "In-tab Stop banner could not be mounted", binding);
    let ack: unknown;
    try {
      ack = await this.#platform.sendContentMessage(
        binding.tab_id,
        binding.frame_id,
        { type: "STOP_BANNER_SHOW", binding } satisfies ContentToolRequest,
        AbortSignal.timeout(BANNER_ACK_TIMEOUT_MS),
      );
    } catch {
      throw unavailable();
    }
    if (
      !isRecord(ack) ||
      ack.type !== "STOP_BANNER_ACK" ||
      ack.binding_id !== binding.binding_id ||
      typeof ack.origin !== "string" ||
      ack.origin !== binding.origin ||
      typeof ack.document_token !== "string" ||
      ack.document_token.length === 0 ||
      (liveDocumentToken !== undefined && ack.document_token !== liveDocumentToken)
    ) {
      throw unavailable();
    }
    if (!this.#isActive(binding)) throw new ProtocolError("stopped", "binding ended while mounting the banner", binding);
    this.#bannerAcks.set(binding.binding_id, ack.document_token);
    return ack.document_token;
  }

  #handleHostStop(msg: StopMessage): void {
    if (this.#isActive(msg.binding)) this.#stopOne(msg.binding.binding_id, false);
  }

  #handleHostEvent(msg: EventMessage): void {
    if (!this.#isActive(msg.binding)) return;
    switch (msg.event) {
      case "approval_updated": {
        const approval =
          asApproval(msg.binding.external_origin_approval) ?? asApproval(msg.detail?.external_origin_approval);
        if (approval === null) return;
        const target = msg.detail?.target_origin;
        try {
          this.#bindings.updateApproval(msg.binding, approval, typeof target === "string" ? target : undefined);
        } catch {
          // An invalid target origin grants nothing.
        }
        return;
      }
      case "tab_changed":
      case "tab_closed":
      case "stopped":
        this.#stopOne(msg.binding.binding_id, false);
        return;
    }
  }

  async #handleTabChanged(live: LiveTabIdentity): Promise<void> {
    let changes: TabChange[];
    try {
      changes = await this.#bindings.handleTabChanged(live);
    } catch {
      return;
    }
    this.#reportTabChanges(changes);
  }

  #reportTabChanges(changes: TabChange[]): void {
    for (const change of changes) {
      this.#bannerAcks.delete(change.previous.binding_id);
      this.#hideBannerIfNoActive(change.previous);
      if (!this.#client.isConnected()) continue;
      try {
        this.#client.sendEvent("tab_changed", change.postChange, {
          previous_origin: change.previous.origin,
          previous_document_id: change.previous.document_id,
        });
      } catch {
        // Host disconnect must not break tab change handling.
      }
    }
  }

  #handleTabClosed(tabId: string): void {
    const closed = this.#bindings.handleTabClosed(tabId);
    for (const binding of closed) {
      this.#bannerAcks.delete(binding.binding_id);
      if (!this.#client.isConnected()) continue;
      try {
        this.#client.sendEvent("tab_closed", binding);
      } catch {
        // Host disconnect must not break tab close handling.
      }
    }
  }

  #revokeAllLocally(): void {
    const calls = this.#contentCallsFor(this.#bindings.listActiveBindings());
    this.#afterLocalRevoke(this.#bindings.stopAll(), calls);
  }

  #stopOne(bindingId: string, notifyHost: boolean): BindingIdentity | null {
    const calls = new Map([[bindingId, [...(this.#inFlightContentCalls.get(bindingId) ?? [])]]]);
    const stopped = this.#bindings.stopBinding(bindingId);
    if (!stopped) return null;
    this.#afterLocalRevoke([stopped], calls);
    if (notifyHost) this.#notifyHostStopped(stopped);
    return stopped;
  }

  #contentCallsFor(bindings: BindingIdentity[]): Map<string, string[]> {
    return new Map(bindings.map((b) => [b.binding_id, [...(this.#inFlightContentCalls.get(b.binding_id) ?? [])]]));
  }

  #afterLocalRevoke(stopped: BindingIdentity[], calls: Map<string, string[]>): void {
    for (const binding of stopped) {
      for (const callId of calls.get(binding.binding_id) ?? []) this.#sendToolAbort(binding, callId);
      this.#bannerAcks.delete(binding.binding_id);
      this.#hideBannerIfNoActive(binding);
    }
  }

  #isActive(binding: BindingIdentity): boolean {
    return this.#bindings.getBindingsForTab(binding.tab_id).some((active) => bindingIdentitiesEqual(active, binding));
  }

  #sendToolAbort(binding: BindingIdentity, callId: string): void {
    const key = callKey(binding.binding_id, callId);
    if (this.#toolAbortSent.has(key)) return;
    this.#toolAbortSent.add(key);
    void this.#sendContent(binding, { type: "TOOL_ABORT", call_id: callId });
  }

  #notifyHostStopped(binding: BindingIdentity): void {
    if (!this.#client.isConnected()) return;
    void this.#client.sendStop(binding).catch(() => undefined);
    try {
      this.#client.sendEvent("stopped", binding);
    } catch {
      // Best-effort host notification.
    }
    void this.#client.sendUnbind(binding.binding_id).catch(() => undefined);
  }

  #hideBannerIfNoActive(binding: BindingIdentity): void {
    if (this.#bindings.getBindingsForTab(binding.tab_id).length > 0) return;
    void this.#sendContent(binding, { type: "STOP_BANNER_HIDE", binding_id: binding.binding_id });
  }

  async #sendContent(binding: Pick<BindingIdentity, "tab_id" | "frame_id">, message: ContentToolRequest): Promise<void> {
    try {
      await this.#platform.sendContentMessage(binding.tab_id, binding.frame_id, message, new AbortController().signal);
    } catch {
      // Content script may not be mounted in this document yet.
    }
  }
}

export function createExtensionRuntime(platform: BrowserPlatform): ExtensionCoreRuntime {
  return new ExtensionCoreRuntime(platform);
}

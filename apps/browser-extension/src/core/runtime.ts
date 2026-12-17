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
  type TabAttachment,
} from "./protocol";
import { TabGroupManager } from "./tab-group";
import { ToolDispatcher, type ToolDispatchResult } from "./tools";

export interface PopupStatusSnapshot {
  connected: boolean;
  daemon_connected: boolean;
  browser: BrowserKind;
  extension_version: string;
  host_name: string;
  active_tab: (LiveTabIdentity & { attachment: TabAttachment | null; bound: boolean }) | null;
  bindings: BindingIdentity[];
}

export type PopupRequest =
  | { type: "POPUP_GET_STATUS" }
  | { type: "POPUP_ATTACH_ACTIVE_TAB"; tab_id?: string }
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

const liveOriginOf = (live: LiveTabIdentity): string | null => originOrNull(live.origin);

function originOrNull(origin: string): string | null {
  try {
    return validateOrigin(origin);
  } catch {
    return null;
  }
}

function liveMatchesTuple(
  tuple: Pick<BindingIdentity, "tab_id" | "frame_id" | "document_id" | "origin">,
  live: LiveTabIdentity | null,
): live is LiveTabIdentity {
  return (
    live !== null &&
    live.tab_id === tuple.tab_id &&
    live.frame_id === tuple.frame_id &&
    live.document_id === tuple.document_id &&
    liveOriginOf(live) === tuple.origin
  );
}

// Without a native documentId, frame-addressed messaging cannot prove which document a first-seen token came from.
function hasPinnableDocumentIdentity(live: LiveTabIdentity, token: string | undefined = live.document_token): boolean {
  return token !== undefined || live.native_document_id === true;
}

function unestablishedIdentity(context: ConstructorParameters<typeof ProtocolError>[2]): ProtocolError {
  return new ProtocolError(
    "identity_mismatch",
    "Document identity not yet established; content script token required when native documentId is unavailable",
    context,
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
    case "POPUP_STOP_ALL":
    case "POPUP_RECONNECT":
      return true;
    case "POPUP_ATTACH_ACTIVE_TAB":
      return value.tab_id === undefined || (typeof value.tab_id === "string" && value.tab_id.length > 0);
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
  // Binding id -> secret channel token tying MAIN-world console capture to that binding.
  readonly #consoleTokens = new Map<string, string>();
  readonly #consoleHookInstalled = new Set<string>();
  // Bootstrap call id -> controller, kept until delivery is decided so a Stop between completion and reply still drops it.
  readonly #bootstrapCalls = new Map<string, AbortController>();
  // Navigate calls that invalidated their own binding on success may still deliver that result.
  readonly #completedNavigations = new Set<string>();
  // `${tabId}:${frameId}` -> callbacks woken by that frame's next CONTENT_READY.
  readonly #contentReadyWaiters = new Map<string, Set<() => void>>();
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

    const epoch = this.#bindings.beginPendingBind(tuple.tab_id);
    const assertNotCancelled = () => {
      if (this.#bindings.isPendingBindCancelled(tuple.tab_id, epoch)) {
        throw new ProtocolError("stopped", "tab was stopped while the bind was pending", request);
      }
    };
    try {
      const attachment = await this.#tabGroups.getAttachment(tuple.tab_id);
      assertNotCancelled();
      if (attachment !== tuple.attachment) {
        throw new ProtocolError("not_bound", `tab ${tuple.tab_id} is not ${tuple.attachment}`, request);
      }
      const preLive = await this.#platform.getTabIdentity(tuple.tab_id, tuple.frame_id);
      assertNotCancelled();
      if (!liveMatchesTuple(tuple, preLive)) {
        throw new ProtocolError("identity_mismatch", "bind does not match the live tab, frame, document or origin", request);
      }
      if (!hasPinnableDocumentIdentity(preLive)) throw unestablishedIdentity(request);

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
      if (!hasPinnableDocumentIdentity(postLive)) {
        this.#notifyHostStopped(binding);
        throw unestablishedIdentity(binding);
      }

      let record: BindingRecord;
      try {
        record = await this.#bindings.registerBinding(binding, postLive);
      } catch (error) {
        this.#notifyHostStopped(binding);
        throw error;
      }
      void this.#ensureBanner(record.binding, record.documentToken, postLive).catch(() => undefined);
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
    this.#abortBootstrapCalls();
    const calls = this.#contentCallsFor(this.#bindings.listActiveBindings());
    const stopped = this.#bindings.stopAll();
    this.#afterLocalRevoke(stopped, calls);
    for (const binding of stopped) this.#notifyHostStopped(binding);
    return stopped;
  }

  // A content script announcing a different instance token means the bound document was replaced, so its grant ends.
  handleContentReady(tabId: string, frameId = "0", instanceToken?: string): void {
    const waiterKey = `${tabId}:${frameId}`;
    const waiters = this.#contentReadyWaiters.get(waiterKey);
    if (waiters !== undefined) {
      this.#contentReadyWaiters.delete(waiterKey);
      for (const wake of waiters) wake();
    }
    for (const binding of this.#bindings.getBindingsForTab(tabId)) {
      if (binding.frame_id !== frameId) continue;
      const pinned = this.#bindings.getRecord(binding.binding_id)?.documentToken;
      if (pinned !== undefined && instanceToken !== undefined && pinned !== instanceToken) {
        void this.#invalidateReplacedDocument(binding, instanceToken);
        continue;
      }
      void this.#platform
        .getTabIdentity(binding.tab_id, binding.frame_id)
        .then((live) => {
          if (!liveMatchesTuple(binding, live)) return undefined;
          // A late token on a tokenless grant is unverifiable without native documentId, so the grant ends.
          if (!hasPinnableDocumentIdentity(live, pinned)) {
            this.#stopOne(binding.binding_id, true);
            return undefined;
          }
          return this.#ensureBanner(binding, instanceToken ?? pinned, live);
        })
        .catch(() => undefined);
    }
  }

  async #invalidateReplacedDocument(binding: BindingIdentity, instanceToken: string): Promise<void> {
    const live = await this.#platform.getTabIdentity(binding.tab_id, binding.frame_id).catch(() => null);
    if (live === null) {
      this.#stopOne(binding.binding_id, true);
      return;
    }
    await this.#handleTabChanged({ ...live, document_token: instanceToken });
  }

  async handlePopupMessage(msg: PopupRequest): Promise<PopupResponse> {
    switch (msg.type) {
      case "POPUP_GET_STATUS": {
        const rawActive = await this.#platform.getActiveTab();
        const active_tab =
          rawActive === null
            ? null
            : {
                ...rawActive,
                attachment: await this.#tabGroups.getAttachment(rawActive.tab_id),
                bound: this.#bindings.getBindingsForTab(rawActive.tab_id).length > 0,
              };
        return {
          connected: this.#client.isConnected(),
          daemon_connected: this.#client.isDaemonConnected(),
          browser: this.#platform.browser,
          extension_version: this.#platform.extensionVersion,
          host_name: NATIVE_HOST_NAME,
          active_tab,
          bindings: this.#bindings.listActiveBindings(),
        };
      }
      case "POPUP_ATTACH_ACTIVE_TAB":
        try {
          return await this.#attachActiveTab(msg.tab_id);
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

  async #attachActiveTab(requestedTabId?: string): Promise<PopupResponse> {
    const tab = await this.#platform.getActiveTab();
    if (!tab) return { ok: false, error: "No active tab" };
    if (requestedTabId !== undefined && tab.tab_id !== requestedTabId) {
      return { ok: false, error: "Active tab changed before attach" };
    }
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
    const boundCreate = msg.tool === "tabs_create" && this.#bindings.getRecord(msg.binding.binding_id) !== undefined;
    if (BOOTSTRAP_TOOLS.includes(msg.tool) && !boundCreate) {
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
      if (BANNER_REQUIRED_TOOLS.includes(msg.tool) && live !== null) {
        documentToken = await this.#ensureBanner(record.binding, record.documentToken, live);
      }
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
            if (calls.size === 0 && this.#inFlightContentCalls.get(binding.binding_id) === calls) {
              this.#inFlightContentCalls.delete(binding.binding_id);
            }
            this.#toolAbortSent.delete(callKey(binding.binding_id, msg.call_id));
          }
        } else {
          outcome = await this.#dispatcher.dispatch(request, signal);
          if (boundCreate) outcome = await this.#bindCreatedTab(binding, outcome, approvedOrigins, signal);
        }
        if (!this.#bindings.isCallActive(binding.binding_id, msg.call_id)) {
          throw new ProtocolError("stopped", "binding was revoked before the call completed", binding);
        }
        return outcome;
      });
      if (isNavigate) {
        navigating = false;
        this.#completedNavigations.add(callKey(binding.binding_id, msg.call_id));
        await this.#settleNavigation(binding, msg.call_id, result.committed);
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
  async #settleNavigation(binding: BindingIdentity, callId: string, committed?: LiveTabIdentity): Promise<void> {
    const change = this.#bindings.clearNavigationInFlight(binding.binding_id, callId, committed);
    if (change !== null) {
      this.#reportTabChanges([change]);
      return;
    }
    const live = await this.#platform.getTabIdentity(binding.tab_id, binding.frame_id);
    if (live !== null) await this.#handleTabChanged(live);
  }

  async #handleBootstrapInvoke(msg: InvokeMessage): Promise<ResultMessage> {
    const controller = new AbortController();
    this.#bootstrapCalls.get(msg.call_id)?.abort();
    this.#bootstrapCalls.set(msg.call_id, controller);
    try {
      return await this.#runBootstrap(msg, controller.signal);
    } catch (error) {
      if (this.#bootstrapCalls.get(msg.call_id) === controller) this.#bootstrapCalls.delete(msg.call_id);
      throw error;
    }
  }

  async #runBootstrap(msg: InvokeMessage, signal: AbortSignal): Promise<ResultMessage> {
    if (msg.tool === "tabs_context") {
      const request = { call_id: msg.call_id, tool: msg.tool, arguments: msg.arguments, binding: msg.binding };
      return resultMessageFor(msg, await this.#dispatcher.dispatch(request, signal));
    }

    if (msg.binding.profile_id !== this.#platform.profileId) {
      throw new ProtocolError("identity_mismatch", "tabs_create profile does not match this browser profile", msg.binding);
    }
    // An unbound frame's claimed approval is unverified, so bootstrap only ever opens about:blank.
    const request = {
      call_id: msg.call_id,
      tool: msg.tool,
      arguments: msg.arguments,
      binding: msg.binding,
      approvedOrigins: new Set<string>(),
    };
    const created = await this.#dispatcher.dispatch(request, signal);
    if (signal.aborted) {
      await this.#platform.closeTab(String((created.result as JsonObject).tab_id)).catch(() => undefined);
      throw new ProtocolError("stopped", "Stop was requested while the tab was being created", msg.binding);
    }
    return resultMessageFor(msg, created);
  }

  // A tab created through a bound grant inherits it only for the exact approved document tabs_create committed.
  async #bindCreatedTab(
    parent: BindingIdentity,
    created: ToolDispatchResult,
    approvedOrigins: ReadonlySet<string>,
    signal: AbortSignal,
  ): Promise<ToolDispatchResult> {
    const landed = created.committed;
    if (landed === undefined) return created;
    const tab = created.result as JsonObject;
    const stopped = () => new ProtocolError("stopped", "Stop was requested while the tab was being created", parent);
    try {
      if (signal.aborted) throw stopped();
      if (!approvedOrigins.has(validateOrigin(landed.origin))) {
        throw new ProtocolError("approval_denied", "New tab landed on an unapproved origin", parent);
      }
      const initialLive = await this.#platform.getTabIdentity(landed.tab_id, landed.frame_id);
      if (
        landed.native_document_id !== true &&
        landed.document_token === undefined &&
        initialLive !== null &&
        initialLive.native_document_id !== true &&
        initialLive.document_token === undefined
      ) {
        await this.#waitForContentReady(landed.tab_id, landed.frame_id, signal);
        const readyLive = await this.#platform.getTabIdentity(landed.tab_id, landed.frame_id);
        if (
          readyLive === null ||
          readyLive.document_id !== landed.document_id ||
          liveOriginOf(readyLive) !== validateOrigin(landed.origin) ||
          readyLive.document_token === undefined
        ) {
          throw new ProtocolError("identity_mismatch", "New tab document changed before its content script was ready", parent);
        }
      }
      if (signal.aborted) throw stopped();
      const binding = await this.bindTab({
        actor_id: parent.actor_id,
        mission_id: parent.mission_id,
        profile_id: parent.profile_id,
        tab_id: landed.tab_id,
        frame_id: landed.frame_id,
        document_id: landed.document_id,
        origin: landed.origin,
        attachment: "akort_tab_group",
      });
      if (signal.aborted) {
        this.#stopOne(binding.binding_id, true);
        throw stopped();
      }
      return { outcome: "ok", result: { ...tab, binding_id: binding.binding_id, binding: { ...binding } } };
    } catch (error) {
      await this.#platform.closeTab(landed.tab_id).catch(() => undefined);
      throw error;
    }
  }

  // Without native documentId a created tab is bindable only once its content script has reported a token.
  async #waitForContentReady(tabId: string, frameId: string, signal: AbortSignal): Promise<void> {
    const key = `${tabId}:${frameId}`;
    let wake: () => void = () => undefined;
    let timeout: ReturnType<typeof setTimeout> | undefined;
    let onAbort: (() => void) | undefined;
    try {
      await new Promise<void>((resolve, reject) => {
        wake = resolve;
        let waiters = this.#contentReadyWaiters.get(key);
        if (waiters === undefined) {
          waiters = new Set();
          this.#contentReadyWaiters.set(key, waiters);
        }
        waiters.add(wake);
        timeout = setTimeout(
          () => reject(new ProtocolError("identity_mismatch", `Content script did not report ready within ${BANNER_ACK_TIMEOUT_MS}ms`)),
          BANNER_ACK_TIMEOUT_MS,
        );
        onAbort = () => reject(new ProtocolError("stopped", "Stop was requested while the tab was being created"));
        if (signal.aborted) onAbort();
        else signal.addEventListener("abort", onAbort, { once: true });
        // CONTENT_READY may have landed between the caller's identity read and this registration.
        void this.#platform
          .getTabIdentity(tabId, frameId)
          .then((live) => {
            if (live?.document_token !== undefined) resolve();
          })
          .catch(() => undefined);
      });
    } finally {
      if (timeout !== undefined) clearTimeout(timeout);
      if (onAbort !== undefined) signal.removeEventListener("abort", onAbort);
      const waiters = this.#contentReadyWaiters.get(key);
      waiters?.delete(wake);
      if (waiters?.size === 0) this.#contentReadyWaiters.delete(key);
    }
  }

  #abortBootstrapCalls(): void {
    const reason = new ProtocolError("stopped", "Stop was requested");
    for (const controller of this.#bootstrapCalls.values()) controller.abort(reason);
  }

  #mayDeliverResult(msg: InvokeMessage): boolean {
    const bootstrap = this.#bootstrapCalls.get(msg.call_id);
    if (bootstrap !== undefined && BOOTSTRAP_TOOLS.includes(msg.tool)) {
      this.#bootstrapCalls.delete(msg.call_id);
      return !bootstrap.signal.aborted;
    }
    if (this.#completedNavigations.delete(callKey(msg.binding.binding_id, msg.call_id))) return true;
    return this.#isActive(msg.binding);
  }

  // Re-pings the Stop banner in the bound document on every use, so a replaced or detached document fails before the tool runs.
  async #ensureBanner(binding: BindingIdentity, expectedToken: string | undefined, live: LiveTabIdentity): Promise<string> {
    const unavailable = () => new ProtocolError("tool_unavailable", "In-tab Stop banner could not be mounted", binding);
    if (!hasPinnableDocumentIdentity(live, expectedToken)) {
      throw new ProtocolError(
        "identity_mismatch",
        "Cannot pin content document identity without native documentId or pre-established document token",
        binding,
      );
    }
    let channelToken = this.#consoleTokens.get(binding.binding_id);
    if (channelToken === undefined) {
      channelToken = crypto.randomUUID();
      this.#consoleTokens.set(binding.binding_id, channelToken);
    }
    if (!this.#consoleHookInstalled.has(binding.binding_id) && this.#platform.installConsoleHook !== undefined) {
      try {
        await this.#platform.installConsoleHook(binding.tab_id, binding.frame_id, binding.document_id, channelToken);
        if (this.#consoleTokens.get(binding.binding_id) === channelToken) this.#consoleHookInstalled.add(binding.binding_id);
      } catch {
        // Console capture is best-effort; the next banner check retries the install.
      }
    }
    let ack: unknown;
    try {
      ack = await this.#platform.sendContentMessage(
        binding.tab_id,
        binding.frame_id,
        {
          type: "STOP_BANNER_SHOW",
          binding,
          console_channel_token: channelToken,
          ...(expectedToken !== undefined ? { expected_document_token: expectedToken } : {}),
        } satisfies ContentToolRequest,
        AbortSignal.timeout(BANNER_ACK_TIMEOUT_MS),
        binding.document_id,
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
      (expectedToken !== undefined && ack.document_token !== expectedToken)
    ) {
      throw unavailable();
    }
    if (!this.#isActive(binding)) throw new ProtocolError("stopped", "binding ended while mounting the banner", binding);
    if (!this.#bindings.setDocumentToken(binding.binding_id, ack.document_token)) {
      throw new ProtocolError("stopped", "binding ended while mounting the banner", binding);
    }
    return ack.document_token;
  }

  #handleHostStop(msg: StopMessage): void {
    if (this.#isActive(msg.binding)) this.#stopOne(msg.binding.binding_id, false);
  }

  #handleHostEvent(msg: EventMessage): void {
    switch (msg.event) {
      case "approval_updated": {
        if (!this.#isActive(msg.binding)) return;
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
      // The host reports the post-change identity, so the old-identity isActive check cannot match it.
      case "tab_changed":
      case "tab_closed": {
        const calls = this.#contentCallsFor([msg.binding]);
        const revoked = this.#bindings.revokeHostChangedBinding(msg.binding);
        if (revoked !== null) this.#afterLocalRevoke([revoked], calls);
        return;
      }
      case "stopped":
        if (this.#isActive(msg.binding)) this.#stopOne(msg.binding.binding_id, false);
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
      this.#forgetBinding(change.previous);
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
      this.#consoleTokens.delete(binding.binding_id);
      this.#consoleHookInstalled.delete(binding.binding_id);
      if (!this.#client.isConnected()) continue;
      try {
        this.#client.sendEvent("tab_closed", binding);
      } catch {
        // Host disconnect must not break tab close handling.
      }
    }
  }

  #revokeAllLocally(): void {
    this.#abortBootstrapCalls();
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
      void this.#platform.abortDocumentScripts?.(binding.tab_id, binding.document_id, binding.binding_id).catch(() => undefined);
      this.#forgetBinding(binding);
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

  // The content script keeps one banner entry per binding, so each ended binding hides its own.
  #forgetBinding(binding: BindingIdentity): void {
    this.#consoleTokens.delete(binding.binding_id);
    this.#consoleHookInstalled.delete(binding.binding_id);
    void this.#sendContent(binding, { type: "STOP_BANNER_HIDE", binding_id: binding.binding_id });
  }

  async #sendContent(binding: BindingIdentity, message: ContentToolRequest): Promise<void> {
    try {
      await this.#platform.sendContentMessage(
        binding.tab_id,
        binding.frame_id,
        message,
        new AbortController().signal,
        binding.document_id,
      );
    } catch {
      // Content script may not be mounted in this document yet.
    }
  }
}

export function createExtensionRuntime(platform: BrowserPlatform): ExtensionCoreRuntime {
  return new ExtensionCoreRuntime(platform);
}

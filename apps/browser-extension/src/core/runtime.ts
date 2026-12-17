// SPDX-License-Identifier: AGPL-3.0-only
import { BindingManager, type TabChange } from "./bindings";
import { NativeMessagingClient } from "./native-client";
import type { BrowserPlatform, ConsoleEntry, ContentToolRequest, LiveTabIdentity } from "./platform";
import {
  ERROR_CODES,
  NATIVE_HOST_NAME,
  ProtocolError,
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
  type JsonValue,
  type ResultMessage,
  type StopMessage,
} from "./protocol";
import { TabGroupManager } from "./tab-group";
import { ToolDispatcher } from "./tools";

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
  | { ok: true; tab_id: string }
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

function resultMessageFor(
  msg: InvokeMessage,
  result: { outcome: "ok"; result: JsonValue } | { outcome: "approval_request"; approval_request: JsonObject },
): ResultMessage {
  if (result.outcome === "ok") {
    return {
      v: 1,
      id: msg.id,
      type: "result",
      call_id: msg.call_id,
      outcome: "ok",
      result: result.result,
      binding: msg.binding,
    };
  }
  return {
    v: 1,
    id: msg.id,
    type: "result",
    call_id: msg.call_id,
    outcome: "approval_request",
    approval_request: result.approval_request,
    binding: msg.binding,
  };
}

function receiptBindingId(receipt: JsonObject | undefined): string | undefined {
  const id = receipt?.binding_id;
  return typeof id === "string" && id.length > 0 ? id : undefined;
}

export class ExtensionCoreRuntime {
  readonly #platform: BrowserPlatform;
  readonly #tabGroups: TabGroupManager;
  readonly #bindings: BindingManager;
  readonly #client: NativeMessagingClient;
  readonly #dispatcher: ToolDispatcher;
  readonly #inFlightContentCalls = new Map<string, Set<string>>();
  readonly #toolAbortSent = new Set<string>();
  #subscriptions: Array<() => void> = [];
  #started = false;

  constructor(platform: BrowserPlatform) {
    this.#platform = platform;
    this.#tabGroups = new TabGroupManager(platform);
    this.#bindings = new BindingManager(this.#tabGroups);
    this.#client = new NativeMessagingClient(platform, {
      onInvoke: (msg) => this.#handleInvoke(msg),
      onHostStop: (msg) => this.#handleHostStop(msg),
      onHostEvent: (msg) => this.#handleHostEvent(msg),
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

  async bindTab(request: BindRequestBinding): Promise<BindingIdentity> {
    if (request.attachment === "akort_tab_group") {
      await this.#tabGroups.ensureTabInAkortGroup(request.tab_id);
    } else if (request.attachment === "user_attached") {
      const attachment = await this.#tabGroups.getAttachment(request.tab_id);
      if (attachment !== "user_attached") {
        throw new ProtocolError("not_bound", `tab ${request.tab_id} is not user-attached`, request);
      }
    }

    const reply = await this.#client.sendBind(request);
    if (reply.outcome === "error") {
      throw new ProtocolError(asErrorCode(reply.error.code), reply.error.message, request);
    }
    if (reply.outcome !== "ok") {
      throw new ProtocolError("internal", `unexpected bind outcome ${reply.outcome}`, request);
    }
    const bindingId = reply.binding?.binding_id ?? receiptBindingId(reply.receipt) ?? request.binding_id;
    if (!bindingId) {
      throw new ProtocolError("invalid_binding", "bind reply did not assign a binding_id", request);
    }
    const identity: BindingIdentity = reply.binding
      ? { ...reply.binding, binding_id: bindingId }
      : { ...request, binding_id: bindingId };
    const record = await this.#bindings.registerBinding(identity);
    void this.#sendContent(record.binding, { type: "STOP_BANNER_SHOW", binding: record.binding });
    return record.binding;
  }

  async unbindTab(bindingId: string): Promise<void> {
    this.#stopOne(bindingId, false);
    await this.#client.sendUnbind(bindingId);
  }

  stopTab(tabId: string): BindingIdentity[] {
    const callsByBinding = new Map<string, string[]>();
    for (const binding of this.#bindings.getBindingsForTab(tabId)) {
      callsByBinding.set(binding.binding_id, [...(this.#inFlightContentCalls.get(binding.binding_id) ?? [])]);
    }
    const stopped = this.#bindings.stopTab(tabId);
    for (const binding of stopped) {
      for (const callId of callsByBinding.get(binding.binding_id) ?? []) this.#sendToolAbort(binding, callId);
      this.#hideBannerIfNoActive(binding);
      this.#notifyHostStopped(binding);
    }
    return stopped;
  }

  stopBinding(bindingId: string): BindingIdentity | null {
    return this.#stopOne(bindingId, true);
  }

  stopAll(): BindingIdentity[] {
    const stopped: BindingIdentity[] = [];
    for (const binding of this.#bindings.listActiveBindings()) {
      const ended = this.#stopOne(binding.binding_id, true);
      if (ended) stopped.push(ended);
    }
    return stopped;
  }

  handleContentReady(tabId: string): void {
    for (const binding of this.#bindings.getBindingsForTab(tabId)) {
      void this.#sendContent(binding, { type: "STOP_BANNER_SHOW", binding });
    }
  }

  async handlePopupMessage(msg: PopupRequest): Promise<PopupResponse> {
    switch (msg.type) {
      case "POPUP_GET_STATUS": {
        const tabs = await this.#platform.listTabs();
        const active = tabs.find((tab) => tab.active) ?? null;
        return {
          connected: this.#client.isConnected(),
          daemon_connected: this.#client.isDaemonConnected(),
          browser: this.#platform.browser,
          extension_version: this.#platform.extensionVersion,
          host_name: NATIVE_HOST_NAME,
          active_tab: active,
          bindings: this.#bindings.listActiveBindings(),
        };
      }
      case "POPUP_ATTACH_ACTIVE_TAB": {
        try {
          const tabs = await this.#platform.listTabs();
          const active = tabs.find((tab) => tab.active);
          if (!active) return { ok: false, error: "No active tab" };
          this.#tabGroups.attachUserTab(active.tab_id);
          return { ok: true, tab_id: active.tab_id };
        } catch (error) {
          return { ok: false, error: error instanceof Error ? error.message : String(error) };
        }
      }
      case "POPUP_DETACH_TAB": {
        try {
          this.stopTab(msg.tab_id);
          this.#tabGroups.detachTab(msg.tab_id);
          return { ok: true };
        } catch (error) {
          return { ok: false, error: error instanceof Error ? error.message : String(error) };
        }
      }
      case "POPUP_STOP_TAB":
        return { ok: true, stopped_count: this.stopTab(msg.tab_id).length };
      case "POPUP_STOP_ALL":
        return { ok: true, stopped_count: this.stopAll().length };
      case "POPUP_RECONNECT": {
        try {
          await this.reconnect();
          return { ok: true };
        } catch (error) {
          return { ok: false, error: error instanceof Error ? error.message : String(error) };
        }
      }
    }
  }

  async #handleInvoke(msg: InvokeMessage): Promise<ResultMessage | ErrorMessage> {
    try {
      const live = await this.#platform.getTabIdentity(msg.binding.tab_id, msg.binding.frame_id);
      await this.#bindings.verifyCallAccess(msg.binding, live);
    } catch (error) {
      return errorMessageFor(msg, error);
    }

    const activeSignals: AbortSignal[] = [];
    const onAbort = () => this.#sendToolAbort(msg.binding, msg.call_id);
    try {
      const result = await this.#bindings.runCall(msg.binding.binding_id, msg.call_id, (signal) => {
        activeSignals.push(signal);
        if (!CONTENT_TOOLS.includes(msg.tool)) {
          return this.#dispatcher.dispatch(
            { call_id: msg.call_id, tool: msg.tool, arguments: msg.arguments, binding: msg.binding },
            signal,
          );
        }
        const callKey = `${msg.binding.binding_id}\0${msg.call_id}`;
        let calls = this.#inFlightContentCalls.get(msg.binding.binding_id);
        if (!calls) this.#inFlightContentCalls.set(msg.binding.binding_id, (calls = new Set()));
        calls.add(msg.call_id);
        signal.addEventListener("abort", onAbort, { once: true });
        return this.#dispatcher
          .dispatch({ call_id: msg.call_id, tool: msg.tool, arguments: msg.arguments, binding: msg.binding }, signal)
          .finally(() => {
            calls?.delete(msg.call_id);
            this.#toolAbortSent.delete(callKey);
          });
      });
      return resultMessageFor(msg, result);
    } catch (error) {
      return errorMessageFor(msg, error);
    } finally {
      for (const signal of activeSignals) signal.removeEventListener("abort", onAbort);
    }
  }

  #handleHostStop(msg: StopMessage): void {
    this.#stopOne(msg.binding.binding_id, false);
  }

  #handleHostEvent(msg: EventMessage): void {
    if (msg.event === "approval_updated") {
      const approval =
        asApproval(msg.binding.external_origin_approval) ?? asApproval(msg.detail?.external_origin_approval);
      if (approval !== null) this.#bindings.updateApproval(msg.binding.binding_id, approval);
      return;
    }
    if (msg.event === "stopped") {
      this.#stopOne(msg.binding.binding_id, false);
    }
  }

  async #handleTabChanged(live: LiveTabIdentity): Promise<void> {
    let changes: TabChange[];
    try {
      changes = await this.#bindings.handleTabChanged(live);
    } catch {
      return;
    }
    for (const change of changes) {
      if (this.#bindings.getBindingsForTab(live.tab_id).length === 0) {
        void this.#sendContent(change.previous, {
          type: "STOP_BANNER_HIDE",
          binding_id: change.previous.binding_id,
        });
      }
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
      if (!this.#client.isConnected()) continue;
      try {
        this.#client.sendEvent("tab_closed", binding);
      } catch {
        // Host disconnect must not break tab close handling.
      }
    }
  }

  #stopOne(bindingId: string, notifyHost: boolean): BindingIdentity | null {
    const calls = [...(this.#inFlightContentCalls.get(bindingId) ?? [])];
    const stopped = this.#bindings.stopBinding(bindingId);
    if (!stopped) return null;
    for (const callId of calls) this.#sendToolAbort(stopped, callId);
    this.#hideBannerIfNoActive(stopped);
    if (notifyHost) this.#notifyHostStopped(stopped);
    return stopped;
  }

  #sendToolAbort(binding: BindingIdentity, callId: string): void {
    const callKey = `${binding.binding_id}\0${callId}`;
    if (this.#toolAbortSent.has(callKey)) return;
    this.#toolAbortSent.add(callKey);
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

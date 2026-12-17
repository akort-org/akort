// SPDX-License-Identifier: AGPL-3.0-only
import type { LiveTabIdentity } from "../core/platform";
import type { BindingIdentity, TabAttachment } from "../core/protocol";
import type { PopupRequest, PopupResponse, PopupStatusSnapshot } from "../core/runtime";

type ActiveTabView = LiveTabIdentity & {
  attachment?: TabAttachment | null;
  bound?: boolean;
};

interface PopupRuntime {
  sendMessage?(message: unknown, callback?: (response: unknown) => void): unknown;
  lastError?: { message?: string };
}

interface RuntimeGlobals {
  browser?: { runtime?: PopupRuntime };
  chrome?: { runtime?: PopupRuntime };
}

function runtimeGlobals(): RuntimeGlobals {
  return globalThis as unknown as RuntimeGlobals;
}

function isPromiseLike(value: unknown): value is PromiseLike<unknown> {
  return (
    (typeof value === "object" || typeof value === "function") &&
    value !== null &&
    "then" in value &&
    typeof (value as { then?: unknown }).then === "function"
  );
}

function sendPopup(message: PopupRequest): Promise<PopupResponse> {
  const globals = runtimeGlobals();
  const browserRuntime = globals.browser?.runtime;
  const chromeRuntime = globals.chrome?.runtime;
  const runtime = browserRuntime ?? chromeRuntime;
  if (!runtime?.sendMessage) return Promise.reject(new Error("Extension runtime is unavailable"));
  return new Promise<PopupResponse>((resolve, reject) => {
    let settled = false;
    const finish = (response: unknown) => {
      if (settled) return;
      settled = true;
      const lastError = runtime.lastError?.message;
      if (lastError) {
        reject(new Error(lastError));
        return;
      }
      if (response === undefined || response === null) {
        reject(new Error("Background script did not respond"));
        return;
      }
      resolve(response as PopupResponse);
    };
    const fail = (error: unknown) => {
      if (settled) return;
      settled = true;
      reject(error instanceof Error ? error : new Error(String(error)));
    };
    try {
      if (browserRuntime !== undefined) {
        // Firefox's Promise API treats a second argument as extensionId, not a callback.
        const result = browserRuntime.sendMessage!(message);
        if (isPromiseLike(result)) result.then(finish, fail);
        else finish(result);
        return;
      }
      const result = chromeRuntime!.sendMessage!(message, finish);
      if (isPromiseLike(result)) result.then(finish, fail);
    } catch (error) {
      fail(error);
    }
  });
}

function byId<T extends HTMLElement>(id: string, ctor: { new (): T }): T {
  const element = document.getElementById(id);
  if (!(element instanceof ctor)) throw new Error(`Missing popup element #${id}`);
  return element;
}

const connectionPill = byId("connection-pill", HTMLSpanElement);
const reconnectButton = byId("reconnect-button", HTMLButtonElement);
const attachmentBadge = byId("attachment-badge", HTMLSpanElement);
const tabTitle = byId("tab-title", HTMLParagraphElement);
const tabOrigin = byId("tab-origin", HTMLParagraphElement);
const toggleAttachButton = byId("toggle-attach-button", HTMLButtonElement);
const stopTabButton = byId("stop-tab-button", HTMLButtonElement);
const bindingsCount = byId("bindings-count", HTMLSpanElement);
const bindingsList = byId("bindings-list", HTMLUListElement);
const bindingsEmpty = byId("bindings-empty", HTMLParagraphElement);
const statusMessage = byId("status-message", HTMLDivElement);
const stopAllButton = byId("stop-all-button", HTMLButtonElement);

let busy = false;
let lastStatus: PopupStatusSnapshot | null = null;
let hasNote = false;

type NoteTone = "ok" | "error" | "info";

function setStatus(text: string, tone: NoteTone): void {
  statusMessage.textContent = text;
  statusMessage.className = `status-message status-${tone}`;
  hasNote = text.length > 0;
}

function clearStatus(): void {
  statusMessage.textContent = "";
  statusMessage.className = "status-message";
  hasNote = false;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function setPill(text: string, tone: "neutral" | "ok" | "warn" | "error"): void {
  connectionPill.textContent = text;
  connectionPill.className = `pill pill-${tone}`;
}

function bindingsForTab(tabId: string | undefined): BindingIdentity[] {
  if (tabId === undefined || lastStatus === null) return [];
  return lastStatus.bindings.filter((binding) => binding.tab_id === tabId);
}

function attachmentLabel(
  attachment: TabAttachment | null,
  bound: boolean,
): { text: string; className: string; attached: boolean } {
  if (attachment === "user_attached") {
    return bound
      ? { text: "User attached", className: "badge badge-blue", attached: true }
      : { text: "User attached (idle)", className: "badge badge-blue", attached: true };
  }
  if (attachment === "akort_tab_group") {
    return { text: "Akort group", className: "badge badge-amber", attached: true };
  }
  if (bound) {
    return { text: "Akort group", className: "badge badge-amber", attached: true };
  }
  return { text: "Not attached", className: "badge badge-neutral", attached: false };
}

function activeTabAttachment(active: ActiveTabView | null, activeBindings: BindingIdentity[]): TabAttachment | null {
  if (active !== null && active.attachment !== undefined && active.attachment !== null) return active.attachment;
  return activeBindings[0]?.attachment ?? null;
}

function activeTabBound(active: ActiveTabView | null, activeBindings: BindingIdentity[]): boolean {
  if (activeBindings.length > 0) return true;
  return active !== null && active.bound === true;
}

function stopSummary(response: PopupResponse): string {
  if ("stopped_count" in response) {
    const count = response.stopped_count;
    return count === 1 ? "Stopped 1 active binding." : `Stopped ${count} active bindings.`;
  }
  return "Stopped.";
}

function applyControlState(): void {
  const active = lastStatus?.active_tab ?? null;
  const activeBindings = bindingsForTab(active?.tab_id);
  const bindingsTotal = lastStatus?.bindings.length ?? 0;
  reconnectButton.disabled = busy;
  toggleAttachButton.disabled = busy || active === null;
  stopTabButton.disabled = busy;
  stopTabButton.hidden = activeBindings.length === 0;
  stopAllButton.disabled = busy || bindingsTotal === 0;
  for (const button of Array.from(bindingsList.querySelectorAll<HTMLButtonElement>("button"))) {
    button.disabled = busy;
  }
}

function renderStatus(status: PopupStatusSnapshot): void {
  lastStatus = status;
  if (status.connected && status.daemon_connected) {
    setPill("Native host connected", "ok");
  } else if (status.connected) {
    setPill("Daemon disconnected", "warn");
  } else {
    setPill("Native host disconnected", "error");
  }

  if (!status.connected && !hasNote) {
    setStatus("Native host is disconnected. Start Akort's browser host, then click Reconnect.", "error");
  }

  const active = status.active_tab as ActiveTabView | null;
  const activeBindings = bindingsForTab(active?.tab_id);
  const attachment = attachmentLabel(
    activeTabAttachment(active, activeBindings),
    activeTabBound(active, activeBindings),
  );

  attachmentBadge.textContent = attachment.text;
  attachmentBadge.className = attachment.className;

  if (active === null) {
    tabTitle.textContent = "No active web tab";
    tabTitle.removeAttribute("title");
    tabOrigin.textContent = "—";
    tabOrigin.removeAttribute("title");
    toggleAttachButton.textContent = "Attach current tab";
  } else {
    const title = active.title && active.title.trim().length > 0 ? active.title : "Untitled tab";
    tabTitle.textContent = title;
    tabTitle.title = title;
    const origin = active.origin.length > 0 ? active.origin : "Not a web page";
    tabOrigin.textContent = origin;
    tabOrigin.title = origin;
    toggleAttachButton.textContent = attachment.attached ? "Detach tab" : "Attach current tab";
  }

  renderBindings(status.bindings);
  applyControlState();
}

function renderBindings(bindings: BindingIdentity[]): void {
  bindingsList.replaceChildren();
  bindingsCount.textContent = String(bindings.length);
  bindingsEmpty.hidden = bindings.length > 0;
  for (const binding of bindings) {
    const item = document.createElement("li");
    item.className = "binding-row";

    const info = document.createElement("div");
    info.className = "binding-info";

    const actor = document.createElement("span");
    actor.className = "binding-actor";
    actor.textContent = `Actor: ${binding.actor_id}`;

    const meta = document.createElement("span");
    meta.className = "binding-meta";
    meta.textContent = `Mission: ${binding.mission_id} · ${binding.origin}`;

    info.appendChild(actor);
    info.appendChild(meta);

    const stopButton = document.createElement("button");
    stopButton.type = "button";
    stopButton.className = "button button-small button-danger";
    stopButton.textContent = "Stop";
    stopButton.setAttribute("aria-label", `Stop agent ${binding.actor_id} on ${binding.origin}`);
    stopButton.disabled = busy;
    stopButton.addEventListener("click", () => {
      void runAction({ type: "POPUP_STOP_TAB", tab_id: binding.tab_id }, stopSummary);
    });

    item.appendChild(info);
    item.appendChild(stopButton);
    bindingsList.appendChild(item);
  }
}

function renderOffline(message: string): void {
  lastStatus = null;
  setPill("Native host disconnected", "error");
  attachmentBadge.textContent = "Not attached";
  attachmentBadge.className = "badge badge-neutral";
  tabTitle.textContent = "No active tab";
  tabOrigin.textContent = "—";
  toggleAttachButton.textContent = "Attach current tab";
  bindingsList.replaceChildren();
  bindingsCount.textContent = "0";
  bindingsEmpty.hidden = false;
  stopTabButton.hidden = true;
  applyControlState();
  setStatus(message, "error");
}

async function refreshStatus(options: { keepNote?: boolean } = {}): Promise<void> {
  if (!options.keepNote) clearStatus();
  try {
    const response = await sendPopup({ type: "POPUP_GET_STATUS" });
    if ("connected" in response && "bindings" in response) {
      renderStatus(response);
      return;
    }
    if ("ok" in response && !response.ok) {
      renderOffline(response.error || "Unable to read extension status");
      return;
    }
    renderOffline("Unexpected status response from background script");
  } catch (error) {
    renderOffline(`Unable to reach background script: ${errorText(error)}`);
  }
}

async function runAction(message: PopupRequest, success?: (response: PopupResponse) => string): Promise<void> {
  if (busy) return;
  busy = true;
  applyControlState();
  let note: { text: string; tone: NoteTone } | null = null;
  try {
    const response = await sendPopup(message);
    if ("ok" in response) {
      if (!response.ok) note = { text: response.error || "Action failed", tone: "error" };
      else if (success) note = { text: success(response), tone: "ok" };
    }
  } catch (error) {
    note = { text: `Action failed: ${errorText(error)}`, tone: "error" };
  } finally {
    busy = false;
  }
  if (note === null) clearStatus();
  else setStatus(note.text, note.tone);
  await refreshStatus({ keepNote: note !== null });
}

reconnectButton.addEventListener("click", () => {
  void runAction({ type: "POPUP_RECONNECT" }, () => "Reconnected to Akort's native host.");
});

toggleAttachButton.addEventListener("click", () => {
  const active = lastStatus?.active_tab as ActiveTabView | null;
  if (active === null) return;
  const activeBindings = bindingsForTab(active.tab_id);
  if (activeTabAttachment(active, activeBindings) !== null || activeBindings.length > 0) {
    void runAction({ type: "POPUP_DETACH_TAB", tab_id: active.tab_id }, () => "Detached current tab.");
  } else {
    void runAction({ type: "POPUP_ATTACH_ACTIVE_TAB" }, () => "Attached current tab. Agents can now bind to it.");
  }
});

stopTabButton.addEventListener("click", () => {
  const active = lastStatus?.active_tab ?? null;
  if (active === null) return;
  void runAction({ type: "POPUP_STOP_TAB", tab_id: active.tab_id }, stopSummary);
});

stopAllButton.addEventListener("click", () => {
  void runAction({ type: "POPUP_STOP_ALL" }, stopSummary);
});

void refreshStatus();

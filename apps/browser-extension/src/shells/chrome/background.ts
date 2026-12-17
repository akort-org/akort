// SPDX-License-Identifier: AGPL-3.0-only
import {
  createExtensionRuntime,
  isPopupRequest,
  parseContentScriptMessage,
  type PopupResponse,
} from "../../core/runtime";
import { ChromePlatformAdapter, type ChromeApi, type ChromeRuntimePort } from "./adapter";

interface ChromeMessageEvent {
  addListener(
    listener: (message: unknown, sender: ChromeMessageSender, sendResponse: (response?: unknown) => void) => boolean | void,
  ): void;
}

interface ChromeMessageSender {
  tab?: { id?: number };
  url?: string;
}

type ChromeBackgroundApi = ChromeApi & {
  runtime: ChromeApi["runtime"] & { onMessage?: ChromeMessageEvent };
};

const api = (globalThis as unknown as { chrome?: ChromeBackgroundApi }).chrome;
if (!api) throw new Error("chrome API is unavailable");

const adapter = new ChromePlatformAdapter(api);
const runtime = createExtensionRuntime(adapter);
runtime.start();

const extensionOrigin = (() => {
  const id = api.runtime.id;
  return typeof id === "string" && id.length > 0 ? `chrome-extension://${id}/` : null;
})();

function isExtensionPopupSender(sender: ChromeMessageSender): boolean {
  if (sender.tab) return false;
  return extensionOrigin === null || sender.url === undefined || sender.url.startsWith(extensionOrigin);
}

function respond(sendResponse: (response?: unknown) => void, response: PopupResponse | { ok: boolean }): void {
  sendResponse(response);
}

api.runtime.onMessage?.addListener((message, sender, sendResponse) => {
  if (isPopupRequest(message)) {
    if (!isExtensionPopupSender(sender)) return false;
    runtime
      .handlePopupMessage(message)
      .then((response) => sendResponse(response))
      .catch((error: unknown) => {
        sendResponse({ ok: false, error: error instanceof Error ? error.message : String(error) });
      });
    return true;
  }

  const contentMessage = parseContentScriptMessage(message);
  if (!contentMessage) return false;

  const tabId = sender.tab?.id;
  switch (contentMessage.type) {
    case "STOP_CLICKED":
      if (tabId !== undefined) {
        adapter.emitStopRequested(String(tabId));
      } else {
        runtime.stopBinding(contentMessage.binding_id);
      }
      respond(sendResponse, { ok: true });
      return false;
    case "CONSOLE_ENTRY":
      if (tabId !== undefined) adapter.recordConsoleEntry(String(tabId), contentMessage.entry);
      respond(sendResponse, { ok: true });
      return false;
    case "CONTENT_READY":
      if (tabId !== undefined) runtime.handleContentReady(String(tabId));
      respond(sendResponse, { ok: true });
      return false;
  }
});

export type { ChromeRuntimePort };

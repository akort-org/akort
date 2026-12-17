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
  id?: string;
  tab?: { id?: number };
  frameId?: number;
  url?: string;
}

type ChromeBackgroundApi = ChromeApi & {
  runtime: ChromeApi["runtime"] & { onMessage?: ChromeMessageEvent };
};

const api = (globalThis as unknown as { chrome?: ChromeBackgroundApi }).chrome;
if (!api) throw new Error("chrome API is unavailable");
const chromeApi = api;

const adapter = new ChromePlatformAdapter(api);
const runtime = createExtensionRuntime(adapter);
runtime.start();

function isExtensionPopupSender(sender: ChromeMessageSender): boolean {
  if (sender.tab) return false;
  if (sender.url === undefined) return false;
  return sender.url.startsWith(chromeApi.runtime.getURL("")) && sender.id === chromeApi.runtime.id;
}

interface ContentReadyMeta {
  instanceToken: string;
  origin: string;
  isTopFrame: boolean;
}

function readContentReadyMeta(message: unknown): ContentReadyMeta | null {
  if (typeof message !== "object" || message === null) return null;
  const record = message as Record<string, unknown>;
  if (
    typeof record.instance_token !== "string" ||
    record.instance_token.length === 0 ||
    typeof record.origin !== "string" ||
    typeof record.is_top_frame !== "boolean"
  ) {
    return null;
  }
  return { instanceToken: record.instance_token, origin: record.origin, isTopFrame: record.is_top_frame };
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
      if (tabId !== undefined) {
        const frameId = String(sender.frameId ?? 0);
        const meta = readContentReadyMeta(message);
        if (meta !== null) {
          adapter.recordContentReady(String(tabId), frameId, meta.instanceToken, meta.origin);
        }
        runtime.handleContentReady(String(tabId), frameId, meta?.instanceToken);
      }
      respond(sendResponse, { ok: true });
      return false;
  }
});

export type { ChromeRuntimePort };

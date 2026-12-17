// SPDX-License-Identifier: AGPL-3.0-only
import {
  createExtensionRuntime,
  isPopupRequest,
  parseContentScriptMessage,
} from "../../core/runtime";
import { FirefoxPlatformAdapter, type FirefoxApi, type FirefoxRuntimePort } from "./adapter";

interface FirefoxMessageEvent {
  addListener(
    listener: (message: unknown, sender: FirefoxMessageSender) => Promise<unknown> | undefined,
  ): void;
}

interface FirefoxMessageSender {
  id?: string;
  tab?: { id?: number };
  frameId?: number;
  documentId?: string;
  url?: string;
}

type FirefoxBackgroundApi = FirefoxApi & {
  runtime: FirefoxApi["runtime"] & { onMessage?: FirefoxMessageEvent };
};

const api = (globalThis as unknown as { browser?: FirefoxBackgroundApi }).browser;
if (!api) throw new Error("browser API is unavailable");
const backgroundApi: FirefoxBackgroundApi = api;

const adapter = new FirefoxPlatformAdapter(backgroundApi);
const runtime = createExtensionRuntime(adapter);
runtime.start();

function isExtensionPopupSender(sender: FirefoxMessageSender): boolean {
  const extensionOriginPrefix = backgroundApi.runtime.getURL("");
  return (
    typeof sender.url === "string" &&
    sender.url.startsWith(extensionOriginPrefix) &&
    !sender.tab &&
    sender.id === backgroundApi.runtime.id
  );
}

function contentReadyFields(value: unknown): { instance_token?: string; origin?: string; is_top_frame?: boolean } {
  if (typeof value !== "object" || value === null) return {};
  const record = value as Record<string, unknown>;
  return {
    ...(typeof record.instance_token === "string" ? { instance_token: record.instance_token } : {}),
    ...(typeof record.origin === "string" ? { origin: record.origin } : {}),
    ...(typeof record.is_top_frame === "boolean" ? { is_top_frame: record.is_top_frame } : {}),
  };
}

backgroundApi.runtime.onMessage?.addListener((message, sender) => {
  if (isPopupRequest(message)) {
    if (!isExtensionPopupSender(sender)) return Promise.resolve(undefined);
    return runtime.handlePopupMessage(message);
  }

  const contentMessage = parseContentScriptMessage(message);
  if (!contentMessage) return undefined;

  const tabId = sender.tab?.id;
  switch (contentMessage.type) {
    case "STOP_CLICKED":
      if (tabId !== undefined) {
        adapter.emitStopRequested(String(tabId));
      } else {
        runtime.stopBinding(contentMessage.binding_id);
      }
      return Promise.resolve({ ok: true });
    case "CONSOLE_ENTRY":
      if (tabId !== undefined) adapter.recordConsoleEntry(String(tabId), contentMessage.entry);
      return Promise.resolve({ ok: true });
    case "CONTENT_READY":
      if (tabId !== undefined) {
        const fields = contentReadyFields(message);
        const frameId = String(sender.frameId ?? 0);
        if (fields.instance_token !== undefined && fields.origin !== undefined) {
          adapter.recordContentReady(String(tabId), frameId, fields.instance_token, fields.origin, sender.documentId);
        }
        runtime.handleContentReady(String(tabId), frameId, fields.instance_token);
      }
      return Promise.resolve({ ok: true });
  }
});

export type { FirefoxRuntimePort };

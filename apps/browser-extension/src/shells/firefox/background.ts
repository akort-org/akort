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
  tab?: { id?: number };
  url?: string;
}

type FirefoxBackgroundApi = FirefoxApi & {
  runtime: FirefoxApi["runtime"] & { onMessage?: FirefoxMessageEvent };
};

const api = (globalThis as unknown as { browser?: FirefoxBackgroundApi }).browser;
if (!api) throw new Error("browser API is unavailable");

const adapter = new FirefoxPlatformAdapter(api);
const runtime = createExtensionRuntime(adapter);
runtime.start();

const extensionOrigin = (() => {
  const id = api.runtime.id;
  return typeof id === "string" && id.length > 0 ? `moz-extension://${id}/` : null;
})();

function isExtensionPopupSender(sender: FirefoxMessageSender): boolean {
  if (sender.tab) return false;
  return extensionOrigin === null || sender.url === undefined || sender.url.startsWith(extensionOrigin);
}

api.runtime.onMessage?.addListener((message, sender) => {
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
      if (tabId !== undefined) runtime.handleContentReady(String(tabId));
      return Promise.resolve({ ok: true });
  }
});

export type { FirefoxRuntimePort };

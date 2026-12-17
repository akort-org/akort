// SPDX-License-Identifier: AGPL-3.0-only
import type { BindingIdentity, BrowserKind, BrowserTool, ErrorCode, JsonObject, JsonValue } from "./protocol";

export interface NativePort {
  postMessage(msg: unknown): void;
  disconnect(): void;
  onMessage(cb: (msg: unknown) => void): () => void;
  onDisconnect(cb: (error?: string) => void): () => void;
}

export interface LiveTabIdentity {
  tab_id: string;
  frame_id: string;
  document_id: string;
  origin: string;
  url: string;
  title?: string;
  group_id?: number | string | null;
  window_id?: number | string | null;
  active?: boolean;
  document_token?: string;
  // True when document_id is the browser's native documentId, false when synthesized.
  native_document_id?: boolean;
}

export interface ConsoleEntry {
  level: "log" | "info" | "warn" | "error" | "debug";
  text: string;
  timestamp_ms: number;
  document_id: string;
  origin: string;
}

export interface NetworkRequestEntry {
  request_id: string;
  method: string;
  url: string;
  status?: number;
  request_headers: Record<string, string>;
  response_headers?: Record<string, string>;
  timestamp_ms: number;
  document_id: string;
  origin: string;
}

// Background → content script.
export type ContentToolRequest =
  | {
      type: "TOOL_EXEC";
      call_id: string;
      tool: BrowserTool;
      arguments: JsonObject;
      binding: BindingIdentity;
      expected_document_token?: string;
    }
  | { type: "TOOL_ABORT"; call_id: string }
  | { type: "STOP_BANNER_SHOW"; binding: BindingIdentity; expected_document_token?: string; console_channel_token?: string }
  | { type: "STOP_BANNER_HIDE"; binding_id: string };

// Content script → background; document_id and origin let the background reject a reply from a replaced document.
export type ContentToolResponse =
  | { type: "TOOL_RESULT"; call_id: string; result: JsonValue; document_id: string; document_token?: string; origin: string }
  | {
      type: "TOOL_ERROR";
      call_id: string;
      code: ErrorCode;
      message: string;
      document_id: string;
      document_token?: string;
      origin: string;
    }
  | { type: "STOP_BANNER_ACK"; binding_id: string; document_token: string; origin: string }
  | { type: "STOP_CLICKED"; binding_id: string };

export interface ScreenshotOptions {
  format?: "png" | "jpeg";
  quality?: number;
}

export interface Screenshot {
  mime_type: string;
  data_base64: string;
  width?: number;
  height?: number;
}

export interface BrowserPlatform {
  readonly browser: BrowserKind;
  readonly extensionVersion: string;
  readonly profileId: string;
  connectNative(hostName: string): NativePort;
  getTabIdentity(tabId: string, frameId?: string): Promise<LiveTabIdentity | null>;
  getActiveTab(): Promise<LiveTabIdentity | null>;
  listTabs(): Promise<LiveTabIdentity[]>;
  createTab(url: string): Promise<LiveTabIdentity>;
  closeTab(tabId: string): Promise<void>;
  ensureAkortTabGroup(tabId: string): Promise<{ groupId: string; nativeGroupSupported: boolean }>;
  isTabInAkortGroup(tabId: string): Promise<boolean>;
  navigateTab(tabId: string, url: string, signal: AbortSignal): Promise<LiveTabIdentity>;
  resizeWindow(tabId: string, width: number, height: number, signal?: AbortSignal): Promise<{ width: number; height: number }>;
  captureScreenshot(tabId: string, options?: ScreenshotOptions, signal?: AbortSignal, expectedDocumentId?: string): Promise<Screenshot>;
  sendContentMessage<T = unknown>(
    tabId: string,
    frameId: string,
    message: unknown,
    signal: AbortSignal,
    expectedDocumentId?: string,
  ): Promise<T>;
  executePageScript(
    tabId: string,
    frameId: string,
    documentId: string,
    code: string,
    signal: AbortSignal,
    bindingId?: string,
  ): Promise<unknown>;
  getConsoleMessages(tabId: string, limit?: number): Promise<ConsoleEntry[]>;
  getNetworkRequests(tabId: string, limit?: number): Promise<NetworkRequestEntry[]>;
  // Adapters capture console and network traffic only for these Akort-managed tabs.
  setManagedTabs?(tabIds: ReadonlySet<string>): void;
  installConsoleHook?(tabId: string, frameId: string, documentId: string, channelToken: string): Promise<void>;
  // Cancels page-world timers, intervals, RAFs and fetches that javascript_tool left behind in this document.
  abortDocumentScripts?(tabId: string, documentId: string, bindingId?: string): Promise<void>;
  onTabChanged(cb: (tab: LiveTabIdentity) => void): () => void;
  onTabClosed(cb: (tabId: string) => void): () => void;
  onStopRequested(cb: (tabId: string) => void): () => void;
}

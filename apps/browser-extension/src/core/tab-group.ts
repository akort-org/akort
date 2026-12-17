// SPDX-License-Identifier: AGPL-3.0-only
import type { BrowserPlatform } from "./platform";
import { ProtocolError, type TabAttachment } from "./protocol";

export type TabGroupPlatform = Pick<BrowserPlatform, "ensureAkortTabGroup" | "isTabInAkortGroup" | "setManagedTabs">;

// Only tabs in the native amber "Akort" group (AKORT_TAB_GROUP_TITLE / AKORT_TAB_GROUP_COLOR_HEX) or explicitly attached are reachable.
export class TabGroupManager {
  readonly #platform: TabGroupPlatform;
  #akortGroupId: string | null = null;
  // Tab id -> grouping generation, so a stale membership check never drops a newer re-group.
  readonly #grouped = new Map<string, number>();
  #generation = 0;
  readonly #userAttached = new Set<string>();

  constructor(platform: TabGroupPlatform) {
    this.#platform = platform;
  }

  getAkortGroupId(): string | null {
    return this.#akortGroupId;
  }

  async ensureTabInAkortGroup(tabId: string): Promise<{ groupId: string; nativeGroupSupported: boolean }> {
    const group = await this.#platform.ensureAkortTabGroup(tabId);
    if (!group.nativeGroupSupported) {
      throw new ProtocolError("tool_unavailable", "Browser does not support native Akort tab groups; attach a tab explicitly instead");
    }
    this.#akortGroupId = group.groupId;
    this.#grouped.set(tabId, ++this.#generation);
    this.#notify();
    return group;
  }

  attachUserTab(tabId: string): void {
    this.#userAttached.add(tabId);
    this.#notify();
  }

  detachTab(tabId: string): void {
    const removed = this.#grouped.delete(tabId);
    if (this.#userAttached.delete(tabId) || removed) this.#notify();
  }

  async getAttachment(tabId: string): Promise<TabAttachment | null> {
    const generation = this.#grouped.get(tabId);
    if (generation !== undefined) {
      const stillGrouped = this.#akortGroupId !== null && (await this.#platform.isTabInAkortGroup(tabId));
      // Re-read after the await: a concurrent detach must win.
      if (stillGrouped && this.#grouped.has(tabId)) return "akort_tab_group";
      if (!stillGrouped && this.#grouped.get(tabId) === generation) {
        this.#grouped.delete(tabId);
        this.#notify();
      }
    }
    return this.#userAttached.has(tabId) ? "user_attached" : null;
  }

  listManagedTabIds(): string[] {
    return [...new Set([...this.#grouped.keys(), ...this.#userAttached])];
  }

  #notify(): void {
    this.#platform.setManagedTabs?.(new Set(this.listManagedTabIds()));
  }
}

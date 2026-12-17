// SPDX-License-Identifier: AGPL-3.0-only
import type { BrowserPlatform } from "./platform";
import type { TabAttachment } from "./protocol";

export type TabGroupPlatform = Pick<BrowserPlatform, "ensureAkortTabGroup" | "isTabInAkortGroup">;

// Only tabs in the amber "Akort" group (AKORT_TAB_GROUP_TITLE / AKORT_TAB_GROUP_COLOR_HEX) or explicitly attached are reachable.
export class TabGroupManager {
  readonly #platform: TabGroupPlatform;
  // Tab id -> whether the browser has a native group we can re-check membership against.
  readonly #managed = new Map<string, boolean>();
  readonly #userAttached = new Set<string>();

  constructor(platform: TabGroupPlatform) {
    this.#platform = platform;
  }

  async ensureTabInAkortGroup(tabId: string): Promise<{ groupId: string; nativeGroupSupported: boolean }> {
    const group = await this.#platform.ensureAkortTabGroup(tabId);
    this.#managed.set(tabId, group.nativeGroupSupported);
    return group;
  }

  attachUserTab(tabId: string): void {
    this.#userAttached.add(tabId);
  }

  detachTab(tabId: string): void {
    this.#managed.delete(tabId);
    this.#userAttached.delete(tabId);
  }

  async getAttachment(tabId: string): Promise<TabAttachment | null> {
    const native = this.#managed.get(tabId);
    if (native !== undefined) {
      const stillGrouped = !native || (await this.#platform.isTabInAkortGroup(tabId));
      // Re-read after the await: a concurrent detach must win.
      if (stillGrouped && this.#managed.has(tabId)) return "akort_tab_group";
      if (!stillGrouped && this.#managed.get(tabId) === native) this.#managed.delete(tabId);
    }
    return this.#userAttached.has(tabId) ? "user_attached" : null;
  }

  listManagedTabIds(): string[] {
    return [...this.#managed.keys()];
  }
}

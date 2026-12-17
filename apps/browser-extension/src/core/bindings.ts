// SPDX-License-Identifier: AGPL-3.0-only
import type { LiveTabIdentity } from "./platform";
import {
  ProtocolError,
  bindingIdentitiesEqual,
  validateBindingIdentity,
  validateOrigin,
  type BindingIdentity,
  type ErrorCode,
  type ExternalOriginApproval,
} from "./protocol";
import type { TabGroupManager } from "./tab-group";

export type BindingState = "active" | "stopped" | "invalidated" | "closed";

export interface BindingRecord {
  state: BindingState;
  binding: BindingIdentity;
  inFlight: Map<string, AbortController>;
}

export interface TabChange {
  previous: BindingIdentity;
  postChange: BindingIdentity;
}

const STATE_ERRORS: Record<Exclude<BindingState, "active">, ErrorCode> = {
  stopped: "stopped",
  invalidated: "identity_mismatch",
  closed: "not_bound",
};

function liveOrigin(live: LiveTabIdentity): string | null {
  try {
    return validateOrigin(live.origin);
  } catch {
    return null;
  }
}

function liveMatches(binding: BindingIdentity, live: LiveTabIdentity): boolean {
  return (
    live.tab_id === binding.tab_id &&
    live.frame_id === binding.frame_id &&
    live.document_id === binding.document_id &&
    liveOrigin(live) === binding.origin
  );
}

export class BindingManager {
  readonly #groups: TabGroupManager;
  readonly #records = new Map<string, BindingRecord>();
  // Every record per tab, tombstones included, so closing a tab frees them all.
  readonly #byTab = new Map<string, Set<string>>();

  constructor(groups: TabGroupManager) {
    this.#groups = groups;
  }

  async registerBinding(input: BindingIdentity): Promise<BindingRecord> {
    const binding = validateBindingIdentity(input);
    const attachment = await this.#groups.getAttachment(binding.tab_id);
    if (attachment === null || (binding.attachment !== undefined && binding.attachment !== attachment)) {
      throw new ProtocolError("not_bound", `tab ${binding.tab_id} is not in the Akort group or attached`, binding);
    }
    if (this.#records.get(binding.binding_id)?.state === "active") {
      throw new ProtocolError("invalid_binding", `binding ${binding.binding_id} is already active`, binding);
    }
    const record: BindingRecord = { state: "active", binding: { ...binding, attachment }, inFlight: new Map() };
    this.#forget(binding.binding_id);
    this.#records.set(binding.binding_id, record);
    let ids = this.#byTab.get(binding.tab_id);
    if (!ids) this.#byTab.set(binding.tab_id, (ids = new Set()));
    ids.add(binding.binding_id);
    return record;
  }

  async verifyCallAccess(incoming: BindingIdentity, live: LiveTabIdentity | null): Promise<BindingRecord> {
    const record = this.#activeRecord(incoming.binding_id);
    if (!bindingIdentitiesEqual(record.binding, incoming)) {
      throw new ProtocolError("identity_mismatch", "call identity does not match the binding", incoming);
    }
    if (live === null || !liveMatches(record.binding, live)) {
      this.#end(record, "invalidated");
      throw new ProtocolError("identity_mismatch", "tab, frame, document or origin changed since bind", incoming);
    }
    const attachment = await this.#groups.getAttachment(record.binding.tab_id);
    this.#activeRecord(incoming.binding_id);
    if (attachment !== record.binding.attachment) {
      this.#end(record, "invalidated");
      throw new ProtocolError("not_bound", `tab ${record.binding.tab_id} left the Akort group or was detached`, incoming);
    }
    if (record.binding.external_origin_approval === "denied") {
      throw new ProtocolError("approval_denied", "external origin access was denied", incoming);
    }
    return record;
  }

  beginCall(bindingId: string, callId: string): AbortController {
    const record = this.#activeRecord(bindingId);
    if (record.inFlight.has(callId)) throw new ProtocolError("internal", `call ${callId} is already in flight`);
    const controller = new AbortController();
    record.inFlight.set(callId, controller);
    return controller;
  }

  endCall(bindingId: string, callId: string): void {
    this.#records.get(bindingId)?.inFlight.delete(callId);
  }

  // Settles with the abort reason the moment the binding is revoked, even if `work` later resolves.
  async runCall<T>(bindingId: string, callId: string, work: (signal: AbortSignal) => Promise<T>): Promise<T> {
    const { signal } = this.beginCall(bindingId, callId);
    const aborted = new Promise<never>((_, reject) => signal.addEventListener("abort", () => reject(signal.reason), { once: true }));
    aborted.catch(() => undefined);
    try {
      const value = await Promise.race([work(signal), aborted]);
      if (signal.aborted) throw signal.reason;
      return value;
    } finally {
      this.endCall(bindingId, callId);
    }
  }

  stopBinding(bindingId: string): BindingIdentity | null {
    const record = this.#records.get(bindingId);
    if (record?.state !== "active") return null;
    this.#end(record, "stopped");
    return record.binding;
  }

  stopTab(tabId: string): BindingIdentity[] {
    return this.#activeOnTab(tabId).map((record) => {
      this.#end(record, "stopped");
      return record.binding;
    });
  }

  // Identity changes are revoked synchronously; only the group-membership re-check awaits.
  async handleTabChanged(live: LiveTabIdentity): Promise<TabChange[]> {
    const changes: TabChange[] = [];
    const origin = liveOrigin(live);
    const invalidate = (record: BindingRecord) => {
      this.#end(record, "invalidated");
      changes.push({
        previous: record.binding,
        postChange: {
          ...record.binding,
          frame_id: live.frame_id,
          document_id: live.document_id,
          origin: origin ?? record.binding.origin,
        },
      });
    };
    const unchanged = this.#activeOnTab(live.tab_id).filter((record) => {
      if (liveMatches(record.binding, live)) return true;
      invalidate(record);
      return false;
    });
    const attachment = unchanged.length > 0 ? await this.#groups.getAttachment(live.tab_id) : null;
    for (const record of unchanged) {
      if (record.state === "active" && record.binding.attachment !== attachment) invalidate(record);
    }
    return changes;
  }

  handleTabClosed(tabId: string): BindingIdentity[] {
    const closed = this.#activeOnTab(tabId).map((record) => {
      this.#end(record, "closed");
      return record.binding;
    });
    for (const id of this.#byTab.get(tabId) ?? []) this.#records.delete(id);
    this.#byTab.delete(tabId);
    this.#groups.detachTab(tabId);
    return closed;
  }

  updateApproval(bindingId: string, approval: ExternalOriginApproval): BindingIdentity | null {
    const record = this.#records.get(bindingId);
    if (record?.state !== "active") return null;
    record.binding = { ...record.binding, external_origin_approval: approval };
    return record.binding;
  }

  listActiveBindings(): BindingIdentity[] {
    return [...this.#records.values()].filter((r) => r.state === "active").map((r) => r.binding);
  }

  getBindingsForTab(tabId: string): BindingIdentity[] {
    return this.#activeOnTab(tabId).map((r) => r.binding);
  }

  #activeRecord(bindingId: string): BindingRecord {
    const record = this.#records.get(bindingId);
    if (!record) throw new ProtocolError("not_bound", `unknown binding ${bindingId}`);
    if (record.state !== "active") {
      throw new ProtocolError(STATE_ERRORS[record.state], `binding ${bindingId} is ${record.state}`, record.binding);
    }
    return record;
  }

  #activeOnTab(tabId: string): BindingRecord[] {
    const out: BindingRecord[] = [];
    for (const id of this.#byTab.get(tabId) ?? []) {
      const record = this.#records.get(id);
      if (record?.state === "active") out.push(record);
    }
    return out;
  }

  #end(record: BindingRecord, state: Exclude<BindingState, "active">): void {
    record.state = state;
    const reason = new ProtocolError(STATE_ERRORS[state], `binding ${record.binding.binding_id} ${state}`, record.binding);
    const controllers = [...record.inFlight.values()];
    record.inFlight.clear();
    for (const controller of controllers) controller.abort(reason);
  }

  #forget(bindingId: string): void {
    const previous = this.#records.get(bindingId);
    if (!previous) return;
    this.#records.delete(bindingId);
    this.#byTab.get(previous.binding.tab_id)?.delete(bindingId);
  }
}

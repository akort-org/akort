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
  // Daemon-approved origins this binding may reach; always includes the bound origin.
  approvedOrigins: Set<string>;
  documentToken: string | undefined;
  inFlight: Map<string, AbortController>;
  inFlightNavigation: Set<string>;
  // Identity change caused by this binding's own navigate, applied when that call settles.
  deferredChange: TabChange | null;
}

export interface TabChange {
  previous: BindingIdentity;
  postChange: BindingIdentity;
  // The new document has no http(s) origin, so postChange keeps the last valid origin.
  opaqueOrigin?: boolean;
}

export interface BindingManagerOptions {
  onInvalidated?: (change: TabChange) => void;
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

function liveMatches(record: Pick<BindingRecord, "binding" | "documentToken">, live: LiveTabIdentity): boolean {
  const { binding } = record;
  return (
    live.tab_id === binding.tab_id &&
    live.frame_id === binding.frame_id &&
    live.document_id === binding.document_id &&
    liveOrigin(live) === binding.origin &&
    (record.documentToken === undefined || live.document_token === record.documentToken)
  );
}

function changeFor(binding: BindingIdentity, live: LiveTabIdentity): TabChange {
  const origin = liveOrigin(live);
  const change: TabChange = {
    previous: binding,
    postChange: { ...binding, frame_id: live.frame_id, document_id: live.document_id, origin: origin ?? binding.origin },
  };
  if (origin === null) change.opaqueOrigin = true;
  return change;
}

export class BindingManager {
  readonly #groups: TabGroupManager;
  readonly #onInvalidated: ((change: TabChange) => void) | undefined;
  readonly #records = new Map<string, BindingRecord>();
  // Every record per tab, tombstones included, so closing a tab frees them all.
  readonly #byTab = new Map<string, Set<string>>();
  // Monotonic stop sequence: a pending bind or registration started before a later stop is cancelled.
  #stopSeq = 0;
  #lastStopAll = 0;
  readonly #lastStopByTab = new Map<string, number>();
  readonly #pendingBinds = new Map<number, { tabId: string; startedAt: number }>();
  #nextPendingToken = 0;

  constructor(groups: TabGroupManager, options: BindingManagerOptions = {}) {
    this.#groups = groups;
    this.#onInvalidated = options.onInvalidated;
  }

  // Registration never confers attachment: the tab must already be grouped or attached as the binding claims.
  async registerBinding(input: BindingIdentity, live: LiveTabIdentity): Promise<BindingRecord> {
    const binding = validateBindingIdentity(input);
    const startedAt = this.#stopSeq;
    if (!liveMatches({ binding, documentToken: live.document_token }, live)) {
      throw new ProtocolError("identity_mismatch", "binding does not match the live tab, frame, document or origin", binding);
    }
    const attachment = await this.#groups.getAttachment(binding.tab_id);
    if (this.#stoppedSince(binding.tab_id, startedAt)) {
      throw new ProtocolError("stopped", `tab ${binding.tab_id} was stopped while binding`, binding);
    }
    if (attachment === null || binding.attachment !== attachment) {
      throw new ProtocolError("not_bound", `tab ${binding.tab_id} is not in the Akort group or attached as claimed`, binding);
    }
    if (this.#records.get(binding.binding_id)?.state === "active") {
      throw new ProtocolError("invalid_binding", `binding ${binding.binding_id} is already active`, binding);
    }
    const record: BindingRecord = {
      state: "active",
      binding,
      approvedOrigins: new Set([binding.origin]),
      documentToken: live.document_token,
      inFlight: new Map(),
      inFlightNavigation: new Set(),
      deferredChange: null,
    };
    this.#forget(binding.binding_id);
    this.#records.set(binding.binding_id, record);
    let ids = this.#byTab.get(binding.tab_id);
    if (!ids) this.#byTab.set(binding.tab_id, (ids = new Set()));
    ids.add(binding.binding_id);
    return record;
  }

  // The stored record is authoritative; the incoming frame can never upgrade approval.
  async verifyCallAccess(incoming: BindingIdentity, live: LiveTabIdentity | null): Promise<BindingRecord> {
    const record = this.#callableRecord(incoming.binding_id);
    if (!bindingIdentitiesEqual(record.binding, incoming)) {
      throw new ProtocolError("identity_mismatch", "call identity does not match the binding", incoming);
    }
    if (record.binding.external_origin_approval === "denied") {
      throw new ProtocolError("approval_denied", "external origin access was denied", record.binding);
    }
    if (live === null || !liveMatches(record, live)) {
      this.#end(record, "invalidated");
      if (live !== null) this.#onInvalidated?.(changeFor(record.binding, live));
      throw new ProtocolError("identity_mismatch", "tab, frame, document or origin changed since bind", record.binding);
    }
    const attachment = await this.#groups.getAttachment(record.binding.tab_id);
    if (this.#callableRecord(incoming.binding_id) !== record) {
      throw new ProtocolError("identity_mismatch", `binding ${incoming.binding_id} was replaced`, incoming);
    }
    if (attachment !== record.binding.attachment) {
      this.#end(record, "invalidated");
      throw new ProtocolError("not_bound", `tab ${record.binding.tab_id} left the Akort group or was detached`, record.binding);
    }
    return record;
  }

  beginPendingBind(tabId: string): number {
    const token = ++this.#nextPendingToken;
    this.#pendingBinds.set(token, { tabId, startedAt: this.#stopSeq });
    return token;
  }

  isPendingBindCancelled(tabId: string, token: number): boolean {
    const pending = this.#pendingBinds.get(token);
    return pending === undefined || pending.tabId !== tabId || this.#stoppedSince(tabId, pending.startedAt);
  }

  endPendingBind(tabId: string, token: number): void {
    if (this.#pendingBinds.get(token)?.tabId === tabId) this.#pendingBinds.delete(token);
  }

  beginCall(bindingId: string, callId: string): AbortController {
    const record = this.#callableRecord(bindingId);
    if (record.inFlight.has(callId)) throw new ProtocolError("internal", `call ${callId} is already in flight`);
    const controller = new AbortController();
    record.inFlight.set(callId, controller);
    return controller;
  }

  endCall(bindingId: string, callId: string): void {
    this.#records.get(bindingId)?.inFlight.delete(callId);
  }

  isCallActive(bindingId: string, callId: string): boolean {
    const record = this.#records.get(bindingId);
    const controller = record?.state === "active" ? record.inFlight.get(callId) : undefined;
    return controller !== undefined && !controller.signal.aborted;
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

  markNavigationInFlight(bindingId: string, callId: string): void {
    this.#callableRecord(bindingId).inFlightNavigation.add(callId);
  }

  // Once the last navigate settles, invalidates and returns the change; committedLive (the document that actually committed) wins over a deferred event.
  clearNavigationInFlight(bindingId: string, callId: string, committedLive?: LiveTabIdentity): TabChange | null {
    const record = this.#records.get(bindingId);
    if (!record || !record.inFlightNavigation.delete(callId) || record.inFlightNavigation.size > 0) return null;
    if (record.state !== "active") return null;
    const deferred = record.deferredChange;
    const previous = deferred?.previous ?? record.binding;
    if (committedLive === undefined) {
      if (deferred === null) return null;
      this.#end(record, "invalidated");
      return deferred;
    }
    const sameDocument =
      committedLive.document_id === record.binding.document_id && liveOrigin(committedLive) === record.binding.origin;
    if (deferred === null && sameDocument) return null;
    this.#end(record, "invalidated");
    return changeFor(previous, committedLive);
  }

  // Host tab_changed carries the post-change identity, so only the stable ownership tuple must match.
  revokeHostChangedBinding(postChange: BindingIdentity): BindingIdentity | null {
    const record = this.#records.get(postChange.binding_id);
    if (record?.state !== "active") return null;
    const { binding } = record;
    if (
      binding.actor_id !== postChange.actor_id ||
      binding.mission_id !== postChange.mission_id ||
      binding.profile_id !== postChange.profile_id ||
      binding.tab_id !== postChange.tab_id
    ) {
      return null;
    }
    this.#end(record, "invalidated");
    return binding;
  }

  getRecord(bindingId: string): BindingRecord | undefined {
    return this.#records.get(bindingId);
  }

  // Pins the first document token reported for an active binding; a different later token is refused.
  setDocumentToken(bindingId: string, token: string): boolean {
    const record = this.#records.get(bindingId);
    if (record?.state !== "active") return false;
    if (record.documentToken === undefined) record.documentToken = token;
    return record.documentToken === token;
  }

  stopBinding(bindingId: string): BindingIdentity | null {
    const record = this.#records.get(bindingId);
    if (record?.state !== "active") return null;
    this.#markStopped(record.binding.tab_id);
    this.#end(record, "stopped");
    return record.binding;
  }

  stopTab(tabId: string): BindingIdentity[] {
    this.#markStopped(tabId);
    return this.#activeOnTab(tabId).map((record) => {
      this.#end(record, "stopped");
      return record.binding;
    });
  }

  stopAll(): BindingIdentity[] {
    this.#lastStopAll = ++this.#stopSeq;
    const stopped: BindingIdentity[] = [];
    for (const record of this.#records.values()) {
      if (record.state !== "active") continue;
      this.#end(record, "stopped");
      stopped.push(record.binding);
    }
    return stopped;
  }

  // A sub-frame change only touches bindings on that frame; a top-frame change replaces every frame in the tab.
  async handleTabChanged(live: LiveTabIdentity): Promise<TabChange[]> {
    const changes: TabChange[] = [];
    const affected = this.#activeOnTab(live.tab_id).filter(
      (record) => live.frame_id === "0" || record.binding.frame_id === live.frame_id,
    );
    const unchanged: BindingRecord[] = [];
    for (const record of affected) {
      if (record.deferredChange === null && liveMatches(record, live)) {
        unchanged.push(record);
        continue;
      }
      const change = changeFor(record.binding, live);
      if (record.inFlightNavigation.size > 0 && live.frame_id === record.binding.frame_id) {
        this.#deferUntilNavigationSettles(record, change);
        continue;
      }
      this.#end(record, "invalidated");
      changes.push(change);
    }
    const attachment = unchanged.length > 0 ? await this.#groups.getAttachment(live.tab_id) : null;
    for (const record of unchanged) {
      if (record.state !== "active" || record.binding.attachment === attachment) continue;
      this.#end(record, "invalidated");
      changes.push({ previous: record.binding, postChange: record.binding });
    }
    return changes;
  }

  handleTabClosed(tabId: string): BindingIdentity[] {
    this.#markStopped(tabId);
    const closed = this.#activeOnTab(tabId).map((record) => {
      this.#end(record, "closed");
      return record.binding;
    });
    for (const id of this.#byTab.get(tabId) ?? []) this.#records.delete(id);
    this.#byTab.delete(tabId);
    this.#groups.detachTab(tabId);
    return closed;
  }

  updateApproval(binding: BindingIdentity, approval: ExternalOriginApproval, targetOrigin?: string): BindingIdentity | null {
    const record = this.#records.get(binding.binding_id);
    if (record?.state !== "active" || !bindingIdentitiesEqual(record.binding, binding)) return null;
    record.binding = { ...record.binding, external_origin_approval: approval };
    if (approval === "approved" && targetOrigin !== undefined) {
      record.approvedOrigins.add(validateOrigin(targetOrigin));
    } else if (approval === "denied" || approval === "pending") {
      record.approvedOrigins = new Set([record.binding.origin]);
    }
    return record.binding;
  }

  listActiveBindings(): BindingIdentity[] {
    return [...this.#records.values()].filter((r) => r.state === "active").map((r) => r.binding);
  }

  getBindingsForTab(tabId: string): BindingIdentity[] {
    return this.#activeOnTab(tabId).map((r) => r.binding);
  }

  #deferUntilNavigationSettles(record: BindingRecord, change: TabChange): void {
    record.deferredChange = { ...change, previous: record.deferredChange?.previous ?? record.binding };
    const reason = new ProtocolError("identity_mismatch", `binding ${record.binding.binding_id} navigated`, record.binding);
    for (const [callId, controller] of record.inFlight) {
      if (record.inFlightNavigation.has(callId)) continue;
      record.inFlight.delete(callId);
      controller.abort(reason);
    }
  }

  #stoppedSince(tabId: string, seq: number): boolean {
    return this.#lastStopAll > seq || (this.#lastStopByTab.get(tabId) ?? 0) > seq;
  }

  #markStopped(tabId: string): void {
    this.#lastStopByTab.set(tabId, ++this.#stopSeq);
  }

  #activeRecord(bindingId: string): BindingRecord {
    const record = this.#records.get(bindingId);
    if (!record) throw new ProtocolError("not_bound", `unknown binding ${bindingId}`);
    if (record.state !== "active") {
      throw new ProtocolError(STATE_ERRORS[record.state], `binding ${bindingId} is ${record.state}`, record.binding);
    }
    return record;
  }

  // An active record whose document already changed under its own navigate accepts no new calls.
  #callableRecord(bindingId: string): BindingRecord {
    const record = this.#activeRecord(bindingId);
    if (record.deferredChange !== null) {
      throw new ProtocolError("identity_mismatch", `binding ${bindingId} navigated away`, record.binding);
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
    record.inFlightNavigation.clear();
    record.deferredChange = null;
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

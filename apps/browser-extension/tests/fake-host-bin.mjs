// SPDX-License-Identifier: AGPL-3.0-only
// Frame-faithful fake akort-browser-host used by end-to-end tests; mirrors crates/akort-browser-host/PROTOCOL.md.

import fs from "node:fs";
import net from "node:net";
import readline from "node:readline";

const PROTOCOL_VERSION = 1;
const MAX_FRAME_BYTES = 1_048_576;
const HOST_VERSION = "0.1.0-fake";
const BROWSER_TOOLS = new Set([
  "tabs_context",
  "tabs_create",
  "navigate",
  "resize_window",
  "read_page",
  "find",
  "get_page_text",
  "screenshot",
  "computer",
  "form_input",
  "javascript_tool",
  "upload_image",
  "read_console_messages",
  "read_network_requests",
  "clip_capture",
  "gif_capture",
]);
const EVENT_NAMES = new Set(["tab_changed", "tab_closed", "approval_updated", "stopped"]);
const ATTACHMENTS = new Set(["akort_tab_group", "user_attached"]);
const APPROVALS = new Set(["not_required", "pending", "approved", "denied"]);
const IDENTITY_KEYS = [
  "binding_id",
  "actor_id",
  "mission_id",
  "profile_id",
  "tab_id",
  "frame_id",
  "document_id",
  "origin",
];
const BINDING_KEYS = new Set([...IDENTITY_KEYS, "attachment", "external_origin_approval"]);
const RESULT_KEYS = new Set([
  "v",
  "id",
  "type",
  "call_id",
  "outcome",
  "result",
  "approval_request",
  "error",
  "receipt",
  "stopped",
  "attachments",
  "binding",
]);
const ERROR_KEYS = new Set(["v", "id", "type", "code", "message", "binding"]);
const ERROR_CODES = new Set([
  "bad_json",
  "frame_too_large",
  "unsupported_version",
  "unknown_type",
  "invalid_binding",
  "not_bound",
  "identity_mismatch",
  "tool_unavailable",
  "approval_denied",
  "daemon_unavailable",
  "stopped",
  "internal",
]);
const ORIGIN_SHAPE = /^https?:\/\/[^/?#@\\\s]+$/i;
const utf8Decoder = new TextDecoder("utf-8", { fatal: true });

const bindings = new Map();
const transcript = [];
const controlReplies = new Map();
const controlClients = new Set();
const pendingHostInvokes = new Map();
const pendingHostStops = new Map();
const invalidReplies = [];
let helloReceived = false;
let bindCounter = 0;
let bindMode = "binding";
let holdNextBind = false;
let heldBind = null;
let hostInvokeCounter = 0;
let hostStopCounter = 0;
let controlCounter = 0;
let closing = false;
let controlFd = null;
if (process.argv.includes("--bind-receipt-result-id")) bindMode = "receipt_result_id";

class HostError extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
}

const isPlainObject = (value) => typeof value === "object" && value !== null && !Array.isArray(value);
const clone = (value) => JSON.parse(JSON.stringify(value));

function unknownField(object, allowed) {
  for (const key of Object.keys(object)) {
    if (!allowed.includes(key)) return key;
  }
  return null;
}

function writeFrame(message, callback) {
  let payload = Buffer.from(JSON.stringify(message), "utf8");
  if (payload.length > MAX_FRAME_BYTES) {
    const oversized = payload.length;
    const id = isPlainObject(message) && (typeof message.id === "string" || message.id === null) ? message.id : undefined;
    let compact = errorFrame(id, "frame_too_large", `outgoing frame of ${oversized} bytes exceeds ${MAX_FRAME_BYTES} bytes`);
    payload = Buffer.from(JSON.stringify(compact), "utf8");
    if (payload.length > MAX_FRAME_BYTES) {
      compact = errorFrame(undefined, "frame_too_large", `outgoing frame exceeds ${MAX_FRAME_BYTES} bytes`);
      payload = Buffer.from(JSON.stringify(compact), "utf8");
    }
  }
  const header = Buffer.alloc(4);
  header.writeUInt32LE(payload.length, 0);
  const frame = Buffer.concat([header, payload]);
  if (callback) process.stdout.write(frame, callback);
  else process.stdout.write(frame);
}

function writeControl(message) {
  const line = `${JSON.stringify(message)}\n`;
  if (controlFd !== null) fs.writeSync(controlFd, line);
  for (const client of controlClients) {
    try {
      client.write(line);
    } catch {
      controlClients.delete(client);
    }
  }
}

function errorFrame(id, code, message, binding) {
  const frame = { v: PROTOCOL_VERSION, type: "error", code, message };
  if (typeof id === "string" || id === null) frame.id = id;
  if (binding !== undefined) frame.binding = binding;
  return frame;
}

function reply(frame) {
  writeFrame(frame);
}

function terminateWithError(id, code, message) {
  if (closing) return;
  closing = true;
  writeFrame(errorFrame(id, code, message), () => {
    try {
      process.stdin.destroy();
    } catch {
      // stdin may already be gone.
    }
    process.exit(0);
  });
}

class HostFrameDecoder {
  constructor() {
    this.buffer = Buffer.alloc(0);
  }

  push(chunk) {
    this.buffer = Buffer.concat([this.buffer, chunk]);
    const frames = [];
    while (this.buffer.length >= 4) {
      const length = this.buffer.readUInt32LE(0);
      if (length === 0) {
        this.buffer = this.buffer.subarray(4);
        frames.push({ error: { code: "bad_json", message: "empty frame", fatal: false } });
        continue;
      }
      if (length > MAX_FRAME_BYTES) {
        this.buffer = Buffer.alloc(0);
        frames.push({
          error: {
            code: "frame_too_large",
            message: `frame of ${length} bytes exceeds ${MAX_FRAME_BYTES} bytes`,
            fatal: true,
          },
        });
        break;
      }
      if (this.buffer.length < 4 + length) break;
      const payload = this.buffer.subarray(4, 4 + length);
      this.buffer = this.buffer.subarray(4 + length);
      frames.push({ payload });
    }
    return frames;
  }
}

function validateOrigin(origin) {
  if (typeof origin !== "string" || !ORIGIN_SHAPE.test(origin)) {
    throw new HostError("invalid_binding", `invalid origin: ${JSON.stringify(origin)}`);
  }
  let url;
  try {
    url = new URL(origin);
  } catch {
    throw new HostError("invalid_binding", `invalid origin: ${JSON.stringify(origin)}`);
  }
  if (url.username || url.password || url.pathname !== "/" || url.search || url.hash || url.origin === "null") {
    throw new HostError("invalid_binding", `invalid origin: ${JSON.stringify(origin)}`);
  }
  return url.origin;
}

function requireString(object, key, what) {
  const value = object[key];
  if (typeof value !== "string" || value.length === 0) {
    throw new HostError("bad_json", `${what}: "${key}" must be a non-empty string`);
  }
  return value;
}

function parseBinding(input, mode) {
  if (!isPlainObject(input)) throw new HostError("invalid_binding", "binding must be an object");
  for (const key of Object.keys(input)) {
    if (!BINDING_KEYS.has(key)) throw new HostError("invalid_binding", `binding: unknown field "${key}"`);
  }
  const out = {};
  for (const key of IDENTITY_KEYS) {
    if (key === "binding_id" && mode !== "bound") {
      const value = input.binding_id;
      if (value === undefined) continue;
      if (typeof value !== "string") throw new HostError("invalid_binding", 'binding: "binding_id" must be a string');
      out.binding_id = value;
      continue;
    }
    const value = input[key];
    if (typeof value !== "string" || value.length === 0) {
      throw new HostError("invalid_binding", `binding: "${key}" must be a non-empty string`);
    }
    out[key] = value;
  }
  out.origin = validateOrigin(out.origin);
  if (input.attachment !== undefined) {
    if (!ATTACHMENTS.has(input.attachment)) throw new HostError("invalid_binding", "binding: bad attachment");
    out.attachment = input.attachment;
  }
  if (input.external_origin_approval !== undefined) {
    if (!APPROVALS.has(input.external_origin_approval)) {
      throw new HostError("invalid_binding", "binding: bad external_origin_approval");
    }
    if (mode === "bind_request" && input.external_origin_approval !== "not_required") {
      throw new HostError("invalid_binding", "bind may not pre-decide external_origin_approval");
    }
    out.external_origin_approval = input.external_origin_approval;
  }
  return out;
}

function identitiesEqual(left, right) {
  return IDENTITY_KEYS.every((key) => left[key] === right[key]);
}

function parseTopLevel(msg, allowed) {
  const unknown = unknownField(msg, allowed);
  if (unknown !== null) throw new HostError("bad_json", `unknown field "${unknown}"`);
}

function parseOptionalId(msg) {
  if (msg.id === undefined) return undefined;
  if (msg.id === null) return null;
  if (typeof msg.id !== "string" || msg.id.length === 0) {
    throw new HostError("bad_json", '"id" must be a non-empty string or null');
  }
  return msg.id;
}

function requireRequestId(msg) {
  if (typeof msg.id !== "string" || msg.id.length === 0) {
    throw new HostError("bad_json", '"id" must be a non-empty string');
  }
  return msg.id;
}

function parseArguments(value) {
  if (!isPlainObject(value)) throw new HostError("bad_json", '"arguments" must be a JSON object');
  return value;
}

function record(entry) {
  transcript.push(entry);
  writeControl({ event: "transcript", entry });
}

function stopBindingRecord(bindingId) {
  const current = bindings.get(bindingId);
  if (!current) return null;
  current.state = "stopped";
  return current;
}

function handleHello(msg) {
  parseTopLevel(msg, ["v", "id", "type", "extension_version", "browser"]);
  const id = requireRequestId(msg);
  const extensionVersion = requireString(msg, "extension_version", "hello");
  if (msg.browser !== "chrome" && msg.browser !== "firefox") {
    throw new HostError("bad_json", 'hello: "browser" must be "chrome" or "firefox"');
  }
  helloReceived = true;
  record({ type: "hello", id, extension_version: extensionVersion, browser: msg.browser });
  reply({
    v: PROTOCOL_VERSION,
    id,
    type: "hello",
    host_version: HOST_VERSION,
    protocol_version: PROTOCOL_VERSION,
    daemon_connected: true,
  });
}

function buildBindReply(id, bindingId, requested, assigned) {
  const binding = clone(assigned);
  if (bindMode === "receipt_result_id") {
    // Receipt.result is proto common.proto Ref { id }; omit binding so extraction must use receipt.result.id.
    return {
      v: PROTOCOL_VERSION,
      id,
      type: "result",
      outcome: "ok",
      receipt: { result: { id: bindingId }, status: "bound" },
    };
  }
  return {
    v: PROTOCOL_VERSION,
    id,
    type: "result",
    outcome: "ok",
    receipt: { binding_id: bindingId, status: "bound" },
    binding,
  };
}

function completeBind(held) {
  bindings.set(held.bindingId, { state: "active", binding: held.assigned });
  record({ type: "bind", id: held.id, binding_id: held.bindingId });
  writeFrame(held.reply);
  writeControl({ event: "bind_replied", binding_id: held.bindingId });
}

function parseReplyBinding(input, mode) {
  if (!isPlainObject(input)) throw new HostError("invalid_binding", "binding must be an object");
  for (const key of Object.keys(input)) {
    if (!BINDING_KEYS.has(key)) throw new HostError("invalid_binding", `binding: unknown field "${key}"`);
  }
  const out = {};
  for (const key of IDENTITY_KEYS) {
    if (key === "binding_id" && mode === "echo") {
      const value = input.binding_id;
      if (value === undefined) continue;
      if (typeof value !== "string") throw new HostError("invalid_binding", 'binding: "binding_id" must be a string');
      out.binding_id = value;
      continue;
    }
    const value = input[key];
    if (typeof value !== "string" || value.length === 0) {
      throw new HostError("invalid_binding", `binding: "${key}" must be a non-empty string`);
    }
    out[key] = value;
  }
  out.origin = validateOrigin(out.origin);
  if (input.attachment !== undefined) {
    if (!ATTACHMENTS.has(input.attachment)) throw new HostError("invalid_binding", "binding: bad attachment");
    out.attachment = input.attachment;
  }
  if (input.external_origin_approval !== undefined) {
    if (!APPROVALS.has(input.external_origin_approval)) {
      throw new HostError("invalid_binding", "binding: bad external_origin_approval");
    }
    out.external_origin_approval = input.external_origin_approval;
  }
  return out;
}

function parseReplyId(msg) {
  if (typeof msg.id !== "string" || msg.id.length === 0) {
    throw new HostError("bad_json", 'reply: "id" must be a non-empty string');
  }
  return msg.id;
}

function requireExactVersion(msg) {
  if (msg.v !== PROTOCOL_VERSION) {
    throw new HostError("bad_json", `reply: "v" must be ${PROTOCOL_VERSION}`);
  }
}

function validateResultReply(msg) {
  const id = parseReplyId(msg);
  requireExactVersion(msg);
  const targets = [
    { kind: "invoke", table: pendingHostInvokes },
    { kind: "stop", table: pendingHostStops },
  ];
  let match = null;
  for (const target of targets) {
    const pending = target.table.get(id);
    if (pending) {
      match = { ...target, pending };
      break;
    }
  }
  if (!match) throw new HostError("bad_json", `reply id ${JSON.stringify(id)} does not match a host-issued invoke or stop`);
  for (const key of Object.keys(msg)) {
    if (!RESULT_KEYS.has(key)) throw new HostError("bad_json", `result: unknown field "${key}"`);
  }
  if (match.kind === "invoke") {
    if (msg.call_id !== match.pending.callId) {
      throw new HostError("bad_json", `result: "call_id" ${JSON.stringify(msg.call_id)} does not match ${JSON.stringify(match.pending.callId)}`);
    }
  } else if (msg.call_id !== undefined && msg.call_id !== null) {
    throw new HostError("bad_json", "stop result must not carry call_id");
  }
  if (msg.binding === undefined) {
    throw new HostError("invalid_binding", "result: binding is required");
  }
  const binding = parseReplyBinding(msg.binding, "bound");
  if (!identitiesEqual(binding, match.pending.binding)) {
    throw new HostError("identity_mismatch", "result binding does not match the host-issued binding");
  }
  if (!["ok", "error", "approval_request"].includes(msg.outcome)) {
    throw new HostError("bad_json", `result: bad outcome ${JSON.stringify(msg.outcome)}`);
  }
  if (match.kind === "stop" && (msg.outcome !== "ok" || msg.stopped !== true)) {
    throw new HostError("bad_json", "stop result must be outcome ok with stopped true");
  }
  return { id, kind: match.kind, callId: match.pending.callId ?? null, pending: match.pending };
}

function validateErrorReply(msg) {
  const id = parseReplyId(msg);
  requireExactVersion(msg);
  for (const key of Object.keys(msg)) {
    if (!ERROR_KEYS.has(key)) throw new HostError("bad_json", `error: unknown field "${key}"`);
  }
  if (typeof msg.code !== "string" || !ERROR_CODES.has(msg.code)) {
    throw new HostError("bad_json", `error: unknown code ${JSON.stringify(msg.code)}`);
  }
  if (typeof msg.message !== "string") throw new HostError("bad_json", "error: message must be a string");
  const targets = [
    { kind: "invoke", table: pendingHostInvokes },
    { kind: "stop", table: pendingHostStops },
  ];
  for (const { kind, table } of targets) {
    const pending = table.get(id);
    if (!pending) continue;
    if (msg.binding !== undefined) {
      const binding = parseReplyBinding(msg.binding, "echo");
      if (!identitiesEqual(binding, pending.binding)) {
        throw new HostError("identity_mismatch", `error binding does not match the ${kind} binding`);
      }
    }
    return { id, kind, callId: pending.callId ?? null, pending };
  }
  throw new HostError("bad_json", `reply id ${JSON.stringify(id)} does not match a host-issued invoke or stop`);
}

function handleBind(msg) {
  parseTopLevel(msg, ["v", "id", "type", "binding"]);
  const id = requireRequestId(msg);
  const requested = parseBinding(msg.binding, "bind_request");
  const providedId = typeof requested.binding_id === "string" && requested.binding_id.length > 0 ? requested.binding_id : null;
  if (providedId !== null && bindings.get(providedId)?.state === "active") {
    throw new HostError("invalid_binding", `binding ${providedId} is already active`);
  }
  let bindingId = providedId;
  if (bindingId === null) {
    bindCounter += 1;
    bindingId = `bind-${bindCounter}`;
  }
  const assigned = {
    ...requested,
    binding_id: bindingId,
    external_origin_approval: requested.external_origin_approval ?? "not_required",
  };
  const replyFrame = buildBindReply(id, bindingId, requested, assigned);
  if (holdNextBind) {
    holdNextBind = false;
    heldBind = { id, bindingId, assigned, reply: replyFrame };
    record({ type: "bind_pending", id, binding_id: bindingId });
    return;
  }
  bindings.set(bindingId, { state: "active", binding: assigned });
  record({ type: "bind", id, binding_id: bindingId });
  reply(replyFrame);
}

function handleUnbind(msg) {
  parseTopLevel(msg, ["v", "id", "type", "binding_id"]);
  const id = requireRequestId(msg);
  const bindingId = requireString(msg, "binding_id", "unbind");
  const existing = bindings.get(bindingId);
  if (!existing) {
    reply(errorFrame(id, "not_bound", `unknown binding ${bindingId}`));
    return;
  }
  bindings.delete(bindingId);
  record({ type: "unbind", id, binding_id: bindingId });
  reply({
    v: PROTOCOL_VERSION,
    id,
    type: "result",
    outcome: "ok",
    receipt: { binding_id: bindingId, status: "unbound" },
  });
}

function handleInvoke(msg) {
  parseTopLevel(msg, ["v", "id", "type", "call_id", "tool", "arguments", "binding"]);
  const id = requireRequestId(msg);
  const callId = requireString(msg, "call_id", "invoke");
  if (typeof msg.tool !== "string") throw new HostError("bad_json", 'invoke: "tool" must be a string');
  if (!BROWSER_TOOLS.has(msg.tool)) throw new HostError("tool_unavailable", `unknown browser tool "${msg.tool}"`);
  const args = parseArguments(msg.arguments);
  const binding = parseBinding(msg.binding, "bound");
  record({ type: "invoke", id, call_id: callId, tool: msg.tool, binding_id: binding.binding_id });
  const entry = bindings.get(binding.binding_id);
  if (!entry) {
    reply(errorFrame(id, "not_bound", `unknown binding ${binding.binding_id}`, binding));
    return;
  }
  if (entry.state === "stopped") {
    reply(errorFrame(id, "stopped", `binding ${binding.binding_id} is stopped`, binding));
    return;
  }
  if (entry.state === "invalidated") {
    reply(errorFrame(id, "identity_mismatch", `binding ${binding.binding_id} was invalidated`, binding));
    return;
  }
  if (entry.state === "closed") {
    reply(errorFrame(id, "not_bound", `binding ${binding.binding_id} is closed`, binding));
    return;
  }
  if (!identitiesEqual(entry.binding, binding)) {
    reply(errorFrame(id, "identity_mismatch", "call identity does not match the binding", binding));
    return;
  }
  if (args.simulate_external_origin === true) {
    const targetOrigin =
      typeof args.target_origin === "string" && args.target_origin.length > 0
        ? args.target_origin
        : "https://external.example";
    reply({
      v: PROTOCOL_VERSION,
      id,
      type: "result",
      call_id: callId,
      outcome: "approval_request",
      approval_request: {
        kind: "browser_origin_approval",
        target_origin: targetOrigin,
        tool: msg.tool,
        binding_id: binding.binding_id,
      },
      binding: clone(entry.binding),
    });
    return;
  }
  reply({
    v: PROTOCOL_VERSION,
    id,
    type: "result",
    call_id: callId,
    outcome: "ok",
    result: { ok: true, tool: msg.tool },
    binding: clone(entry.binding),
  });
}

function handleStop(msg) {
  parseTopLevel(msg, ["v", "id", "type", "binding"]);
  const id = parseOptionalId(msg);
  const binding = parseBinding(msg.binding, "bound");
  const existing = stopBindingRecord(binding.binding_id);
  record({ type: "stop", id: id === undefined ? null : id, binding_id: binding.binding_id });
  reply({
    v: PROTOCOL_VERSION,
    id: id === undefined ? null : id,
    type: "result",
    outcome: "ok",
    stopped: true,
    binding: existing ? clone(existing.binding) : clone(binding),
  });
}

function handleEvent(msg) {
  parseTopLevel(msg, ["v", "id", "type", "event", "binding", "detail"]);
  parseOptionalId(msg);
  if (!EVENT_NAMES.has(msg.event)) throw new HostError("bad_json", `event: unknown event ${JSON.stringify(msg.event)}`);
  const binding = parseBinding(msg.binding, "bound");
  if (msg.detail !== undefined && !isPlainObject(msg.detail)) {
    throw new HostError("bad_json", "event: detail must be a JSON object");
  }
  const existing = bindings.get(binding.binding_id);
  if (msg.event === "stopped") {
    if (existing) existing.state = "stopped";
  } else if (msg.event === "tab_changed") {
    if (existing) {
      existing.state = "invalidated";
      existing.binding = clone(binding);
    }
  } else if (msg.event === "tab_closed") {
    if (existing) existing.state = "closed";
  } else if (msg.event === "approval_updated") {
    if (existing) {
      const approval =
        binding.external_origin_approval ??
        (isPlainObject(msg.detail) ? msg.detail.external_origin_approval : undefined);
      if (APPROVALS.has(approval)) existing.binding = { ...existing.binding, external_origin_approval: approval };
    }
  }
  record({ type: "event", id: msg.id === undefined ? null : msg.id, event: msg.event, binding_id: binding.binding_id });
}

function handleHostReply(msg) {
  let validated;
  try {
    validated = msg.type === "result" ? validateResultReply(msg) : validateErrorReply(msg);
  } catch (error) {
    const failure = error instanceof HostError ? error : new HostError("internal", String(error));
    invalidReplies.push({ type: msg.type, id: msg.id ?? null, code: failure.code, message: failure.message, response: clone(msg) });
    writeControl({ event: "invalid_reply", code: failure.code, message: failure.message, response: clone(msg) });
    return;
  }
  const { id, kind, callId, pending } = validated;
  const table = kind === "invoke" ? pendingHostInvokes : pendingHostStops;
  table.delete(id);
  const entry = {
    type: "host_invoke_reply",
    id,
    call_id: callId,
    response_type: msg.type,
    outcome: typeof msg.outcome === "string" ? msg.outcome : null,
    code: typeof msg.code === "string" ? msg.code : null,
    response: clone(msg),
  };
  record(entry);
  writeControl({ event: "host_invoke_reply", ...entry });
}

function snapshot() {
  return {
    hello_received: helloReceived,
    bind_counter: bindCounter,
    bind_mode: bindMode,
    held_bind: heldBind ? { id: heldBind.id, binding_id: heldBind.bindingId } : null,
    invalid_replies: clone(invalidReplies),
    bindings: [...bindings.values()].map((entry) => ({ state: entry.state, binding: clone(entry.binding) })),
    transcript: clone(transcript),
  };
}

function handleControl(msg) {
  if (!isPlainObject(msg)) return { ok: false, error: { code: "bad_json", message: "control message must be an object" } };
  if (msg.action === "snapshot") return { ok: true, snapshot: snapshot() };
  if (msg.action === "set_bind_mode") {
    if (msg.mode !== "binding" && msg.mode !== "receipt_result_id") {
      return { ok: false, error: { code: "bad_json", message: `unknown bind mode ${JSON.stringify(msg.mode)}` } };
    }
    bindMode = msg.mode;
    return { ok: true };
  }
  if (msg.action === "hold_next_bind") {
    holdNextBind = true;
    return { ok: true };
  }
  if (msg.action === "release_bind") {
    if (heldBind === null) return { ok: false, error: { code: "not_bound", message: "no held bind" } };
    const held = heldBind;
    heldBind = null;
    completeBind(held);
    return { ok: true, binding_id: held.bindingId };
  }
  if (msg.action === "host_event") {
    let binding;
    try {
      if (msg.binding !== undefined) binding = parseBinding(msg.binding, "bound");
      else if (typeof msg.binding_id === "string") {
        const entry = bindings.get(msg.binding_id);
        if (!entry) return { ok: false, error: { code: "not_bound", message: `unknown binding ${msg.binding_id}` } };
        binding = clone(entry.binding);
      } else {
        return { ok: false, error: { code: "bad_json", message: "host_event needs binding or binding_id" } };
      }
    } catch (error) {
      const failure = error instanceof HostError ? error : new HostError("internal", String(error));
      return { ok: false, error: { code: failure.code, message: failure.message } };
    }
    if (!EVENT_NAMES.has(msg.event)) {
      return { ok: false, error: { code: "bad_json", message: `unknown event ${JSON.stringify(msg.event)}` } };
    }
    const frame = { v: PROTOCOL_VERSION, type: "event", event: msg.event, binding };
    if (msg.detail !== undefined) {
      frame.detail = msg.detail;
      if (
        msg.event === "approval_updated" &&
        isPlainObject(msg.detail) &&
        APPROVALS.has(msg.detail.external_origin_approval)
      ) {
        frame.binding = { ...binding, external_origin_approval: msg.detail.external_origin_approval };
        const existing = bindings.get(binding.binding_id);
        if (existing) existing.binding = clone(frame.binding);
      }
    }
    if (msg.event === "stopped") {
      const existing = bindings.get(binding.binding_id);
      if (existing) existing.state = "stopped";
    }
    record({ type: "event", id: null, event: msg.event, binding_id: binding.binding_id });
    writeFrame(frame);
    return { ok: true };
  }
  if (msg.action === "host_stop") {
    let binding;
    try {
      if (msg.binding !== undefined) binding = parseBinding(msg.binding, "bound");
      else if (typeof msg.binding_id === "string") {
        const entry = bindings.get(msg.binding_id);
        if (!entry) return { ok: false, error: { code: "not_bound", message: `unknown binding ${msg.binding_id}` } };
        binding = clone(entry.binding);
      } else {
        return { ok: false, error: { code: "bad_json", message: "host_stop needs binding or binding_id" } };
      }
    } catch (error) {
      const failure = error instanceof HostError ? error : new HostError("internal", String(error));
      return { ok: false, error: { code: failure.code, message: failure.message } };
    }
    hostStopCounter += 1;
    const stopId = `host-stop-${hostStopCounter}`;
    pendingHostStops.set(stopId, { binding: clone(binding), callId: null });
    writeFrame({ v: PROTOCOL_VERSION, id: stopId, type: "stop", binding });
    return { ok: true, stop_id: stopId };
  }
  if (msg.action !== "invoke") {
    return { ok: false, error: { code: "bad_json", message: `unknown control action ${JSON.stringify(msg.action)}` } };
  }
  let binding;
  try {
    if (msg.binding !== undefined) {
      binding = parseBinding(msg.binding, "bound");
    } else if (typeof msg.binding_id === "string") {
      const entry = bindings.get(msg.binding_id);
      if (!entry) return { ok: false, error: { code: "not_bound", message: `unknown binding ${msg.binding_id}` } };
      binding = clone(entry.binding);
    } else {
      return { ok: false, error: { code: "bad_json", message: "control invoke needs binding or binding_id" } };
    }
  } catch (error) {
    const failure = error instanceof HostError ? error : new HostError("internal", String(error));
    return { ok: false, error: { code: failure.code, message: failure.message } };
  }
  if (typeof msg.tool !== "string" || !BROWSER_TOOLS.has(msg.tool)) {
    return { ok: false, error: { code: "tool_unavailable", message: `unknown browser tool ${JSON.stringify(msg.tool)}` } };
  }
  let args;
  try {
    args = msg.arguments === undefined ? {} : parseArguments(msg.arguments);
  } catch (error) {
    const failure = error instanceof HostError ? error : new HostError("internal", String(error));
    return { ok: false, error: { code: failure.code, message: failure.message } };
  }
  const callId =
    typeof msg.call_id === "string" && msg.call_id.length > 0 ? msg.call_id : `fake-call-${++hostInvokeCounter}`;
  hostInvokeCounter += 1;
  const hostId = `host-${hostInvokeCounter}`;
  pendingHostInvokes.set(hostId, { callId, binding: clone(binding) });
  writeFrame({
    v: PROTOCOL_VERSION,
    id: hostId,
    type: "invoke",
    call_id: callId,
    tool: msg.tool,
    arguments: args,
    binding: clone(binding),
  });
  return { ok: true, host_id: hostId, call_id: callId };
}

function handleProtocolMessage(msg) {
  if (!isPlainObject(msg)) {
    reply(errorFrame(undefined, "bad_json", "message must be a JSON object"));
    return;
  }
  if (typeof msg.v !== "number") {
    reply(errorFrame(undefined, "bad_json", 'message: "v" must be a number'));
    return;
  }
  const headerId = typeof msg.id === "string" || msg.id === null ? msg.id : undefined;
  if (msg.v !== PROTOCOL_VERSION) {
    terminateWithError(headerId, "unsupported_version", `unsupported protocol version ${msg.v}`);
    return;
  }
  if (typeof msg.type !== "string") {
    reply(errorFrame(headerId, "unknown_type", `unknown message type ${JSON.stringify(msg.type)}`));
    return;
  }
  if (msg.type === "result" || msg.type === "error") {
    handleHostReply(msg);
    return;
  }
  if (msg.type === "hello") {
    try {
      handleHello(msg);
    } catch (error) {
      const failure = error instanceof HostError ? error : new HostError("internal", String(error));
      reply(errorFrame(headerId, failure.code, failure.message));
    }
    return;
  }
  if (!["bind", "unbind", "invoke", "stop", "event"].includes(msg.type)) {
    reply(errorFrame(headerId, "unknown_type", `unknown message type ${JSON.stringify(msg.type)}`));
    return;
  }
  if (!helloReceived) {
    reply(errorFrame(headerId, "not_bound", "hello handshake is required before calls"));
    return;
  }
  try {
    if (msg.type === "bind") handleBind(msg);
    else if (msg.type === "unbind") handleUnbind(msg);
    else if (msg.type === "invoke") handleInvoke(msg);
    else if (msg.type === "stop") handleStop(msg);
    else handleEvent(msg);
  } catch (error) {
    const failure = error instanceof HostError ? error : new HostError("internal", String(error));
    const binding = isPlainObject(msg.binding) && msg.type !== "bind" ? msg.binding : undefined;
    reply(errorFrame(headerId, failure.code, failure.message, binding));
  }
}

function handleFramePayload(payload) {
  let msg;
  try {
    const text = utf8Decoder.decode(payload);
    msg = JSON.parse(text);
  } catch {
    reply(errorFrame(undefined, "bad_json", "frame is not valid JSON"));
    return;
  }
  if (isPlainObject(msg) && msg.v !== PROTOCOL_VERSION) {
    const id = typeof msg.id === "string" || msg.id === null ? msg.id : undefined;
    terminateWithError(id, "unsupported_version", `unsupported protocol version ${String(msg.v)}`);
    return;
  }
  handleProtocolMessage(msg);
}

const controlSocketIndex = process.argv.indexOf("--control-socket");
if (controlSocketIndex >= 0) {
  const socketPath = process.argv[controlSocketIndex + 1];
  if (typeof socketPath === "string" && socketPath.length > 0) {
    try {
      fs.unlinkSync(socketPath);
    } catch {
      // Socket file may not exist yet.
    }
    const server = net.createServer((socket) => {
      controlClients.add(socket);
      let buffer = "";
      socket.on("data", (chunk) => {
        buffer += chunk.toString();
        let newline = buffer.indexOf("\n");
        while (newline >= 0) {
          const line = buffer.slice(0, newline);
          buffer = buffer.slice(newline + 1);
          newline = buffer.indexOf("\n");
          if (line.trim().length === 0) continue;
          controlCounter += 1;
          const fallbackId = `control-${controlCounter}`;
          let parsed;
          try {
            parsed = JSON.parse(line);
          } catch {
            socket.write(`${JSON.stringify({ id: fallbackId, ok: false, error: { code: "bad_json", message: "control line is not valid JSON" } })}\n`);
            continue;
          }
          const replyId =
            isPlainObject(parsed) && typeof parsed.id === "string" && parsed.id.length > 0 ? parsed.id : fallbackId;
          const result = handleControl(parsed);
          socket.write(`${JSON.stringify({ id: replyId, ...result })}\n`);
        }
      });
      socket.on("close", () => controlClients.delete(socket));
      socket.on("error", () => controlClients.delete(socket));
    });
    server.on("error", () => undefined);
    server.listen(socketPath);
  }
}

const controlFdIndex = process.argv.indexOf("--control-fd");
if (controlFdIndex >= 0) {
  const fd = Number(process.argv[controlFdIndex + 1] ?? "3");
  if (Number.isInteger(fd) && fd >= 3) {
    controlFd = fd;
    const controlInput = fs.createReadStream(null, { fd, autoClose: false });
    const rl = readline.createInterface({ input: controlInput });
    rl.on("line", (line) => {
      if (line.trim().length === 0) return;
      controlCounter += 1;
      const fallbackId = `control-${controlCounter}`;
      let parsed;
      try {
        parsed = JSON.parse(line);
      } catch {
        writeControl({ id: fallbackId, ok: false, error: { code: "bad_json", message: "control line is not valid JSON" } });
        return;
      }
      const replyId =
        isPlainObject(parsed) && typeof parsed.id === "string" && parsed.id.length > 0 ? parsed.id : fallbackId;
      const result = handleControl(parsed);
      writeControl({ id: replyId, ...result });
    });
  }
}

const decoder = new HostFrameDecoder();
process.stdin.on("data", (chunk) => {
  if (closing) return;
  const frames = decoder.push(chunk);
  for (const frame of frames) {
    if (closing) return;
    if (frame.error) {
      if (frame.error.fatal) {
        terminateWithError(undefined, frame.error.code, frame.error.message);
        return;
      }
      reply(errorFrame(undefined, frame.error.code, frame.error.message));
      continue;
    }
    handleFramePayload(frame.payload);
  }
});
process.stdin.on("end", () => {
  process.exit(0);
});
process.stdin.on("error", () => {
  process.exit(0);
});
process.stdout.on("error", () => {
  process.exit(0);
});
process.stdin.resume();

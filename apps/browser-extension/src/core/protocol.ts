// SPDX-License-Identifier: AGPL-3.0-only
// Native Messaging protocol v1 between the extension and akort-browser-host; see crates/akort-browser-host/PROTOCOL.md.

export const PROTOCOL_VERSION = 1 as const;
export const MAX_FRAME_BYTES = 1_048_576;
export const NATIVE_HOST_NAME = "dev.akort.browser_host";
export const FIREFOX_EXTENSION_ID = "browser-extension@akort.dev";
export const AKORT_TAB_GROUP_TITLE = "Akort";
export const AKORT_TAB_GROUP_COLOR_HEX = "#E5A93B";

export const BROWSER_TOOLS = [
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
] as const;

export const ERROR_CODES = [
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
] as const;

export const EVENT_NAMES = ["tab_changed", "tab_closed", "approval_updated", "stopped"] as const;

export const MESSAGE_TYPES = ["hello", "bind", "unbind", "invoke", "result", "event", "stop", "error"] as const;

const BROWSER_KINDS = ["chrome", "firefox"] as const;
const TAB_ATTACHMENTS = ["akort_tab_group", "user_attached"] as const;
const EXTERNAL_ORIGIN_APPROVALS = ["not_required", "pending", "approved", "denied"] as const;
const RESULT_OUTCOMES = ["ok", "error", "approval_request"] as const;

export type BrowserTool = (typeof BROWSER_TOOLS)[number];
export type ErrorCode = (typeof ERROR_CODES)[number];
export type EventName = (typeof EVENT_NAMES)[number];
export type MessageType = (typeof MESSAGE_TYPES)[number];
export type BrowserKind = (typeof BROWSER_KINDS)[number];
export type TabAttachment = (typeof TAB_ATTACHMENTS)[number];
export type ExternalOriginApproval = (typeof EXTERNAL_ORIGIN_APPROVALS)[number];
export type ResultOutcome = (typeof RESULT_OUTCOMES)[number];

export type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };
export type JsonObject = { [key: string]: JsonValue };

export interface BindingIdentity {
  binding_id: string;
  actor_id: string;
  mission_id: string;
  profile_id: string;
  tab_id: string;
  frame_id: string;
  document_id: string;
  origin: string;
  attachment?: TabAttachment;
  external_origin_approval?: ExternalOriginApproval;
}

// The daemon assigns binding_id on bind, so a bind may omit it and may not pre-decide approval.
export type BindRequestBinding = Omit<BindingIdentity, "binding_id" | "external_origin_approval"> & {
  binding_id?: string;
  external_origin_approval?: "not_required";
};

// An error frame echoes whatever binding the failed request carried, including an unassigned bind.
export type EchoedBinding = Omit<BindingIdentity, "binding_id"> & { binding_id?: string };

export type MessageId = string | null;

export interface HelloRequest {
  v: 1;
  id: string;
  type: "hello";
  extension_version: string;
  browser: BrowserKind;
}

export interface HelloReply {
  v: 1;
  id: string;
  type: "hello";
  host_version: string;
  protocol_version: 1;
  daemon_connected: boolean;
}

export interface BindMessage {
  v: 1;
  id: string;
  type: "bind";
  binding: BindRequestBinding;
}

export interface UnbindMessage {
  v: 1;
  id: string;
  type: "unbind";
  binding_id: string;
}

export interface InvokeMessage {
  v: 1;
  id: string;
  type: "invoke";
  call_id: string;
  tool: BrowserTool;
  arguments: JsonObject;
  binding: BindingIdentity;
}

export interface ToolError {
  code: string;
  message: string;
}

interface ResultBase {
  v: 1;
  id?: MessageId;
  type: "result";
  call_id?: string;
  attachments?: JsonObject[];
  binding?: BindingIdentity;
}

export interface ResultOk extends ResultBase {
  outcome: "ok";
  result?: JsonValue;
  receipt?: JsonObject;
  stopped?: boolean;
}

export interface ResultApprovalRequest extends ResultBase {
  outcome: "approval_request";
  approval_request: JsonObject;
}

export interface ResultToolError extends ResultBase {
  outcome: "error";
  error: ToolError;
}

export type ResultMessage = ResultOk | ResultApprovalRequest | ResultToolError;

export interface EventMessage {
  v: 1;
  id?: MessageId;
  type: "event";
  event: EventName;
  binding: BindingIdentity;
  detail?: JsonObject;
}

export interface StopMessage {
  v: 1;
  id?: MessageId;
  type: "stop";
  binding: BindingIdentity;
}

export interface ErrorMessage {
  v: 1;
  id?: MessageId;
  type: "error";
  code: ErrorCode;
  message: string;
  binding?: EchoedBinding;
}

export type ProtocolMessage =
  | HelloRequest
  | HelloReply
  | BindMessage
  | UnbindMessage
  | InvokeMessage
  | ResultMessage
  | EventMessage
  | StopMessage
  | ErrorMessage;

export class ProtocolError extends Error {
  readonly code: ErrorCode;
  readonly binding: EchoedBinding | undefined;

  constructor(code: ErrorCode, message: string, binding?: EchoedBinding) {
    super(message);
    this.name = "ProtocolError";
    this.code = code;
    this.binding = binding;
  }
}

type Fields = Record<string, unknown>;

const includes = <T extends string>(list: readonly T[], value: unknown): value is T =>
  typeof value === "string" && (list as readonly string[]).includes(value);

function isPlainObject(value: unknown): value is Fields {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return false;
  const proto = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

// Keys holding `undefined` are treated as absent, matching what JSON.stringify would send.
function fieldsOf(value: Fields, allowed: readonly string[], code: ErrorCode, what: string): Fields {
  const out: Fields = {};
  for (const [key, field] of Object.entries(value)) {
    if (field === undefined) continue;
    if (!allowed.includes(key)) throw new ProtocolError(code, `${what}: unknown field "${key}"`);
    out[key] = field;
  }
  return out;
}

export const MAX_JSON_DEPTH = 128;

// Explicit stack with per-element pushes: spreading a wide array into push() overflows the argument limit.
export function isJsonValue(root: unknown): root is JsonValue {
  const values: unknown[] = [root];
  const depths: number[] = [0];
  while (values.length > 0) {
    const value = values.pop();
    const depth = depths.pop() as number;
    if (value === null || typeof value === "string" || typeof value === "boolean") continue;
    if (typeof value === "number") {
      if (!Number.isFinite(value)) return false;
      continue;
    }
    let children: unknown[];
    if (Array.isArray(value)) children = value;
    else if (isPlainObject(value)) children = Object.values(value);
    else return false;
    if (children.length === 0) continue;
    if (depth >= MAX_JSON_DEPTH) return false;
    for (let i = 0; i < children.length; i++) {
      values.push(children[i]);
      depths.push(depth + 1);
    }
  }
  return true;
}

// Bind replies carry the assigned id on `binding`, a legacy `receipt.binding_id`, or `receipt.result.id` (common.proto Receipt.result: Ref).
export function extractBoundIdFromResult(reply: ResultMessage): string | null {
  const nonEmpty = (value: unknown): string | null => (typeof value === "string" && value.length > 0 ? value : null);
  const fromBinding = nonEmpty(reply.binding?.binding_id);
  if (fromBinding !== null) return fromBinding;
  if (reply.outcome !== "ok" || reply.receipt === undefined) return null;
  const fromReceipt = nonEmpty(reply.receipt.binding_id);
  if (fromReceipt !== null) return fromReceipt;
  const ref = reply.receipt.result;
  return isPlainObject(ref) ? nonEmpty(ref.id) : null;
}

const badJson = (message: string) => new ProtocolError("bad_json", message);

function requireString(fields: Fields, key: string, what: string, code: ErrorCode = "bad_json"): string {
  const value = fields[key];
  if (typeof value !== "string" || value.length === 0) {
    throw new ProtocolError(code, `${what}: "${key}" must be a non-empty string`);
  }
  return value;
}

function requireJsonObject(value: unknown, what: string): JsonObject {
  if (!isPlainObject(value) || !isJsonValue(value)) throw badJson(`${what} must be a JSON object`);
  return value as JsonObject;
}

const ORIGIN_SHAPE = /^https?:\/\/[^/?#@\\\s]+$/i;

export function validateOrigin(origin: string): string {
  const invalid = () => new ProtocolError("invalid_binding", `invalid origin: ${JSON.stringify(origin)}`);
  if (typeof origin !== "string" || !ORIGIN_SHAPE.test(origin)) throw invalid();
  let url: URL;
  try {
    url = new URL(origin);
  } catch {
    throw invalid();
  }
  if (url.username || url.password || url.pathname !== "/" || url.search || url.hash || url.origin === "null") {
    throw invalid();
  }
  return url.origin;
}

const IDENTITY_KEYS = [
  "binding_id",
  "actor_id",
  "mission_id",
  "profile_id",
  "tab_id",
  "frame_id",
  "document_id",
  "origin",
] as const;
const BINDING_KEYS = [...IDENTITY_KEYS, "attachment", "external_origin_approval"];

type BindingMode = "bound" | "bind_request" | "echo";

function parseBinding(input: unknown, mode: "bound"): BindingIdentity;
function parseBinding(input: unknown, mode: "bind_request"): BindRequestBinding;
function parseBinding(input: unknown, mode: "echo"): EchoedBinding;
function parseBinding(input: unknown, mode: BindingMode): EchoedBinding {
  if (!isPlainObject(input)) throw new ProtocolError("invalid_binding", "binding must be an object");
  const fields = fieldsOf(input, BINDING_KEYS, "invalid_binding", "binding");
  const out: Fields = {};
  for (const key of IDENTITY_KEYS) {
    if (key === "binding_id" && mode !== "bound") {
      const id = fields.binding_id;
      if (id === undefined) continue;
      if (typeof id !== "string") throw new ProtocolError("invalid_binding", 'binding: "binding_id" must be a string');
      out.binding_id = id;
      continue;
    }
    out[key] = requireString(fields, key, "binding", "invalid_binding");
  }
  out.origin = validateOrigin(out.origin as string);
  if (fields.attachment !== undefined) {
    if (!includes(TAB_ATTACHMENTS, fields.attachment)) throw new ProtocolError("invalid_binding", "binding: bad attachment");
    out.attachment = fields.attachment;
  }
  const approval = fields.external_origin_approval;
  if (approval !== undefined) {
    if (!includes(EXTERNAL_ORIGIN_APPROVALS, approval)) {
      throw new ProtocolError("invalid_binding", "binding: bad external_origin_approval");
    }
    if (mode === "bind_request" && approval !== "not_required") {
      throw new ProtocolError("invalid_binding", "bind may not pre-decide external_origin_approval");
    }
    out.external_origin_approval = approval;
  }
  return out as EchoedBinding;
}

export function validateBindingIdentity(input: unknown): BindingIdentity {
  return parseBinding(input, "bound");
}

export function bindingIdentitiesEqual(a: BindingIdentity, b: BindingIdentity): boolean {
  return IDENTITY_KEYS.every((key) => a[key] === b[key]);
}

function parseId(fields: Fields, required: boolean, what: string): MessageId | undefined {
  const id = fields.id;
  if (id === undefined) {
    if (required) throw badJson(`${what}: "id" is required`);
    return undefined;
  }
  if (id === null && !required) return null;
  if (typeof id !== "string" || id.length === 0) throw badJson(`${what}: "id" must be a non-empty string`);
  return id;
}

const withId = <T extends object>(message: T, id: MessageId | undefined): T =>
  id === undefined ? message : { ...message, id };

function parseHello(input: Fields): HelloRequest | HelloReply {
  if ("host_version" in input && input.host_version !== undefined) {
    const f = fieldsOf(input, ["v", "id", "type", "host_version", "protocol_version", "daemon_connected"], "bad_json", "hello");
    if (f.protocol_version !== PROTOCOL_VERSION) throw badJson("hello: protocol_version must be 1");
    if (typeof f.daemon_connected !== "boolean") throw badJson("hello: daemon_connected must be a boolean");
    return {
      v: 1,
      id: parseId(f, true, "hello") as string,
      type: "hello",
      host_version: requireString(f, "host_version", "hello"),
      protocol_version: 1,
      daemon_connected: f.daemon_connected,
    };
  }
  const f = fieldsOf(input, ["v", "id", "type", "extension_version", "browser"], "bad_json", "hello");
  if (!includes(BROWSER_KINDS, f.browser)) throw badJson('hello: "browser" must be "chrome" or "firefox"');
  return {
    v: 1,
    id: parseId(f, true, "hello") as string,
    type: "hello",
    extension_version: requireString(f, "extension_version", "hello"),
    browser: f.browser,
  };
}

function parseResult(input: Fields): ResultMessage {
  const f = fieldsOf(
    input,
    ["v", "id", "type", "call_id", "outcome", "result", "approval_request", "error", "receipt", "stopped", "attachments", "binding"],
    "bad_json",
    "result",
  );
  const base: Omit<ResultBase, "id"> = { v: 1, type: "result" };
  if (f.call_id !== undefined) base.call_id = requireString(f, "call_id", "result");
  if (f.attachments !== undefined) {
    if (!Array.isArray(f.attachments)) throw badJson("result: attachments must be an array");
    base.attachments = f.attachments.map((a) => requireJsonObject(a, "result: attachment"));
  }
  if (f.binding !== undefined) base.binding = parseBinding(f.binding, "bound");
  const id = parseId(f, false, "result");
  const forbid = (keys: string[]) => {
    for (const key of keys) if (f[key] !== undefined) throw badJson(`result: "${key}" not allowed with outcome "${String(f.outcome)}"`);
  };

  switch (f.outcome) {
    case "ok": {
      forbid(["approval_request", "error"]);
      const ok: ResultOk = { ...base, outcome: "ok" };
      if (f.result !== undefined) {
        if (!isJsonValue(f.result)) throw badJson("result: result must be JSON");
        ok.result = f.result;
      }
      if (f.receipt !== undefined) ok.receipt = requireJsonObject(f.receipt, "result: receipt");
      if (f.stopped !== undefined) {
        if (typeof f.stopped !== "boolean") throw badJson("result: stopped must be a boolean");
        ok.stopped = f.stopped;
      }
      if (ok.result === undefined && ok.receipt === undefined && ok.stopped === undefined) {
        throw badJson('result: outcome "ok" needs result, receipt or stopped');
      }
      return withId(ok, id);
    }
    case "approval_request":
      forbid(["result", "error", "receipt", "stopped"]);
      if (f.approval_request === undefined) throw badJson("result: approval_request is required");
      return withId(
        { ...base, outcome: "approval_request", approval_request: requireJsonObject(f.approval_request, "result: approval_request") },
        id,
      );
    case "error": {
      forbid(["result", "approval_request", "receipt", "stopped"]);
      if (!isPlainObject(f.error)) throw badJson("result: error is required");
      const e = fieldsOf(f.error, ["code", "message"], "bad_json", "result.error");
      if (typeof e.message !== "string") throw badJson("result.error: message must be a string");
      return withId({ ...base, outcome: "error", error: { code: requireString(e, "code", "result.error"), message: e.message } }, id);
    }
    default:
      throw badJson(`result: outcome must be one of ${RESULT_OUTCOMES.join(", ")}`);
  }
}

export function parseProtocolMessage(input: unknown): ProtocolMessage {
  if (!isPlainObject(input)) throw badJson("message must be a JSON object");
  if (typeof input.v !== "number") throw badJson('message: "v" must be a number');
  if (input.v !== PROTOCOL_VERSION) throw new ProtocolError("unsupported_version", `unsupported protocol version ${input.v}`);
  if (!includes(MESSAGE_TYPES, input.type)) throw new ProtocolError("unknown_type", `unknown message type ${JSON.stringify(input.type)}`);

  switch (input.type) {
    case "hello":
      return parseHello(input);
    case "bind": {
      const f = fieldsOf(input, ["v", "id", "type", "binding"], "bad_json", "bind");
      return { v: 1, id: parseId(f, true, "bind") as string, type: "bind", binding: parseBinding(f.binding, "bind_request") };
    }
    case "unbind": {
      const f = fieldsOf(input, ["v", "id", "type", "binding_id"], "bad_json", "unbind");
      return { v: 1, id: parseId(f, true, "unbind") as string, type: "unbind", binding_id: requireString(f, "binding_id", "unbind") };
    }
    case "invoke": {
      const f = fieldsOf(input, ["v", "id", "type", "call_id", "tool", "arguments", "binding"], "bad_json", "invoke");
      if (typeof f.tool !== "string") throw badJson('invoke: "tool" must be a string');
      if (!includes(BROWSER_TOOLS, f.tool)) throw new ProtocolError("tool_unavailable", `unknown browser tool "${f.tool}"`);
      return {
        v: 1,
        id: parseId(f, true, "invoke") as string,
        type: "invoke",
        call_id: requireString(f, "call_id", "invoke"),
        tool: f.tool,
        arguments: requireJsonObject(f.arguments, "invoke: arguments"),
        binding: parseBinding(f.binding, "bound"),
      };
    }
    case "result":
      return parseResult(input);
    case "event": {
      const f = fieldsOf(input, ["v", "id", "type", "event", "binding", "detail"], "bad_json", "event");
      if (!includes(EVENT_NAMES, f.event)) throw badJson(`event: unknown event ${JSON.stringify(f.event)}`);
      const event: EventMessage = { v: 1, type: "event", event: f.event, binding: parseBinding(f.binding, "bound") };
      if (f.detail !== undefined) event.detail = requireJsonObject(f.detail, "event: detail");
      return withId(event, parseId(f, false, "event"));
    }
    case "stop": {
      const f = fieldsOf(input, ["v", "id", "type", "binding"], "bad_json", "stop");
      return withId<StopMessage>({ v: 1, type: "stop", binding: parseBinding(f.binding, "bound") }, parseId(f, false, "stop"));
    }
    case "error": {
      const f = fieldsOf(input, ["v", "id", "type", "code", "message", "binding"], "bad_json", "error");
      if (!includes(ERROR_CODES, f.code)) throw badJson(`error: unknown code ${JSON.stringify(f.code)}`);
      if (typeof f.message !== "string") throw badJson("error: message must be a string");
      const error: ErrorMessage = { v: 1, type: "error", code: f.code, message: f.message };
      if (f.binding !== undefined) error.binding = parseBinding(f.binding, "echo");
      return withId(error, parseId(f, false, "error"));
    }
  }
}

const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });

function parseJsonText(raw: string): ProtocolMessage {
  let value: unknown;
  try {
    value = JSON.parse(raw);
  } catch {
    throw badJson("frame is not valid JSON");
  }
  return parseProtocolMessage(value);
}

const tooLarge = (bytes: number) =>
  new ProtocolError("frame_too_large", `frame of ${bytes} bytes exceeds ${MAX_FRAME_BYTES} bytes`);

export function parseJsonMessage(raw: string): ProtocolMessage {
  // UTF-8 never uses fewer bytes than UTF-16 code units, and at most three per unit.
  if (raw.length > MAX_FRAME_BYTES) throw tooLarge(raw.length);
  if (raw.length * 3 > MAX_FRAME_BYTES) {
    const bytes = encoder.encode(raw).length;
    if (bytes > MAX_FRAME_BYTES) throw tooLarge(bytes);
  }
  return parseJsonText(raw);
}

export function encodeNativeFrame(message: ProtocolMessage): Uint8Array {
  const payload = encoder.encode(JSON.stringify(parseProtocolMessage(message)));
  if (payload.length > MAX_FRAME_BYTES) throw tooLarge(payload.length);
  const frame = new Uint8Array(4 + payload.length);
  new DataView(frame.buffer).setUint32(0, payload.length, true);
  frame.set(payload, 4);
  return frame;
}

// After any protocol error the stream is unrecoverable, so the decoder stays failed and the caller closes the port.
export class NativeFrameDecoder {
  #header = new Uint8Array(4);
  #headerFill = 0;
  #payload: Uint8Array | null = null;
  #payloadFill = 0;
  #failure: ProtocolError | null = null;

  push(chunk: Uint8Array): ProtocolMessage[] {
    if (this.#failure) throw this.#failure;
    try {
      return this.#drain(chunk);
    } catch (error) {
      this.#failure = error instanceof ProtocolError ? error : new ProtocolError("internal", String(error));
      throw this.#failure;
    }
  }

  #drain(chunk: Uint8Array): ProtocolMessage[] {
    const messages: ProtocolMessage[] = [];
    let offset = 0;
    while (offset < chunk.length) {
      if (this.#payload === null) {
        const take = Math.min(4 - this.#headerFill, chunk.length - offset);
        this.#header.set(chunk.subarray(offset, offset + take), this.#headerFill);
        this.#headerFill += take;
        offset += take;
        if (this.#headerFill < 4) break;
        const length = new DataView(this.#header.buffer).getUint32(0, true);
        if (length === 0) throw badJson("empty frame");
        if (length > MAX_FRAME_BYTES) throw tooLarge(length);
        this.#payload = new Uint8Array(length);
        this.#payloadFill = 0;
        this.#headerFill = 0;
        continue;
      }
      const take = Math.min(this.#payload.length - this.#payloadFill, chunk.length - offset);
      this.#payload.set(chunk.subarray(offset, offset + take), this.#payloadFill);
      this.#payloadFill += take;
      offset += take;
      if (this.#payloadFill < this.#payload.length) break;
      const payload = this.#payload;
      this.#payload = null;
      let text: string;
      try {
        text = decoder.decode(payload);
      } catch {
        throw badJson("frame is not valid UTF-8");
      }
      messages.push(parseJsonText(text));
    }
    return messages;
  }
}

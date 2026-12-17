// SPDX-License-Identifier: AGPL-3.0-only
import { describe, expect, it } from "vitest";
import {
  BROWSER_TOOLS,
  ERROR_CODES,
  EVENT_NAMES,
  MAX_FRAME_BYTES,
  NativeFrameDecoder,
  PROTOCOL_VERSION,
  ProtocolError,
  MAX_JSON_DEPTH,
  bindingIdentitiesEqual,
  encodeNativeFrame,
  extractBoundIdFromResult,
  isJsonValue,
  parseJsonMessage,
  parseProtocolMessage,
  validateBindingIdentity,
  validateOrigin,
  type BindingIdentity,
  type ErrorCode,
  type ProtocolMessage,
  type ResultMessage,
} from "../src/core/protocol";

const binding = {
  binding_id: "b1",
  actor_id: "actor",
  mission_id: "mission",
  profile_id: "profile",
  tab_id: "12",
  frame_id: "0",
  document_id: "doc-1",
  origin: "https://example.com",
} satisfies BindingIdentity;

function expectCode(fn: () => unknown, code: ErrorCode): void {
  try {
    fn();
  } catch (error) {
    expect(error).toBeInstanceOf(ProtocolError);
    expect((error as ProtocolError).code).toBe(code);
    return;
  }
  throw new Error(`expected ProtocolError(${code})`);
}

function frameOf(payload: Uint8Array): Uint8Array {
  const out = new Uint8Array(4 + payload.length);
  new DataView(out.buffer).setUint32(0, payload.length, true);
  out.set(payload, 4);
  return out;
}

const utf8 = (s: string) => new TextEncoder().encode(s);

describe("constants", () => {
  it("freezes protocol constants", () => {
    expect(PROTOCOL_VERSION).toBe(1);
    expect(MAX_FRAME_BYTES).toBe(1_048_576);
  });

  it("lists every tool, error code and event in PROTOCOL.md order", () => {
    expect(BROWSER_TOOLS).toEqual([
      "tabs_context", "tabs_create", "navigate", "resize_window", "read_page", "find",
      "get_page_text", "screenshot", "computer", "form_input", "javascript_tool", "upload_image",
      "read_console_messages", "read_network_requests", "clip_capture", "gif_capture",
    ]);
    expect(ERROR_CODES).toEqual([
      "bad_json", "frame_too_large", "unsupported_version", "unknown_type", "invalid_binding",
      "not_bound", "identity_mismatch", "tool_unavailable", "approval_denied",
      "daemon_unavailable", "stopped", "internal",
    ]);
    expect(EVENT_NAMES).toEqual(["tab_changed", "tab_closed", "approval_updated", "stopped"]);
  });
});

describe("validateOrigin", () => {
  it("accepts and normalizes http(s) origins", () => {
    expect(validateOrigin("https://example.com")).toBe("https://example.com");
    expect(validateOrigin("HTTPS://Example.COM")).toBe("https://example.com");
    expect(validateOrigin("http://localhost:8080")).toBe("http://localhost:8080");
    expect(validateOrigin("https://example.com:443")).toBe("https://example.com");
    expect(validateOrigin("http://[::1]:3000")).toBe("http://[::1]:3000");
  });

  it.each([
    "",
    "example.com",
    "https://example.com/",
    "https://example.com/path",
    "https://example.com?q=1",
    "https://example.com#frag",
    "https://user:pass@example.com",
    "https://user@example.com",
    "javascript:alert(1)",
    "file:///etc/passwd",
    "chrome://settings",
    "data:text/html,hi",
    "about:blank",
    "ftp://example.com",
    "https://",
    " https://example.com",
  ])("rejects %j", (origin) => {
    expectCode(() => validateOrigin(origin), "invalid_binding");
  });
});

describe("validateBindingIdentity", () => {
  it("accepts a full tuple and normalizes origin", () => {
    expect(validateBindingIdentity({ ...binding, origin: "HTTPS://EXAMPLE.com" })).toEqual(binding);
    const withOptional = {
      ...binding,
      attachment: "user_attached",
      external_origin_approval: "pending",
    };
    expect(validateBindingIdentity(withOptional)).toEqual(withOptional);
  });

  it("rejects unknown keys, missing or empty fields, and bad enums", () => {
    expectCode(() => validateBindingIdentity({ ...binding, extra: 1 }), "invalid_binding");
    expectCode(() => validateBindingIdentity({ ...binding, tab_id: "" }), "invalid_binding");
    expectCode(() => validateBindingIdentity({ ...binding, tab_id: 12 }), "invalid_binding");
    expectCode(() => validateBindingIdentity({ ...binding, binding_id: "" }), "invalid_binding");
    const { document_id: _omit, ...missing } = binding;
    expectCode(() => validateBindingIdentity(missing), "invalid_binding");
    expectCode(() => validateBindingIdentity({ ...binding, attachment: "pinned" }), "invalid_binding");
    expectCode(
      () => validateBindingIdentity({ ...binding, external_origin_approval: "maybe" }),
      "invalid_binding",
    );
    expectCode(() => validateBindingIdentity({ ...binding, origin: "file:///x" }), "invalid_binding");
    expectCode(() => validateBindingIdentity(null), "invalid_binding");
    expectCode(() => validateBindingIdentity([binding]), "invalid_binding");
  });
});

describe("bindingIdentitiesEqual", () => {
  it("compares all eight tuple fields and ignores status fields", () => {
    expect(bindingIdentitiesEqual(binding, { ...binding })).toBe(true);
    expect(
      bindingIdentitiesEqual(binding, { ...binding, attachment: "akort_tab_group", external_origin_approval: "approved" }),
    ).toBe(true);
    for (const key of [
      "binding_id", "actor_id", "mission_id", "profile_id", "tab_id", "frame_id", "document_id", "origin",
    ] as const) {
      expect(bindingIdentitiesEqual(binding, { ...binding, [key]: `${binding[key]}x` })).toBe(false);
    }
  });
});

describe("parseProtocolMessage", () => {
  const valid: ProtocolMessage[] = [
    { v: 1, id: "1", type: "hello", extension_version: "1.2.3", browser: "chrome" },
    { v: 1, id: "1", type: "hello", host_version: "0.1.0", protocol_version: 1, daemon_connected: true },
    { v: 1, id: "2", type: "bind", binding },
    { v: 1, id: "3", type: "unbind", binding_id: "b1" },
    { v: 1, id: "4", type: "invoke", call_id: "c1", tool: "navigate", arguments: { url: "https://a.test" }, binding },
    { v: 1, id: "4", type: "result", call_id: "c1", outcome: "ok", result: { ok: true }, attachments: [], binding },
    { v: 1, id: "4", type: "result", call_id: "c1", outcome: "approval_request", approval_request: { kind: "owner_request", id: "r1" }, binding },
    { v: 1, id: "4", type: "result", call_id: "c1", outcome: "error", error: { code: "x", message: "y" }, binding },
    { v: 1, id: "2", type: "result", outcome: "ok", receipt: { id: "rcpt" }, binding },
    { v: 1, id: null, type: "result", outcome: "ok", result: { stopped: true }, stopped: true },
    { v: 1, type: "event", event: "tab_changed", binding, detail: { reason: "navigation" } },
    { v: 1, type: "stop", binding },
    { v: 1, id: "4", type: "error", code: "invalid_binding", message: "nope", binding },
    { v: 1, id: null, type: "error", code: "bad_json", message: "garbage" },
  ];

  it.each(valid.map((m) => [m.type, m] as const))("accepts %s", (_type, message) => {
    expect(parseProtocolMessage(message)).toEqual(message);
  });

  it("allows bind to omit binding_id or send it empty, but not later messages", () => {
    const { binding_id: _omit, ...unassigned } = binding;
    expect(parseProtocolMessage({ v: 1, id: "2", type: "bind", binding: unassigned })).toEqual({
      v: 1, id: "2", type: "bind", binding: unassigned,
    });
    expect(parseProtocolMessage({ v: 1, id: "2", type: "bind", binding: { ...binding, binding_id: "" } }))
      .toMatchObject({ type: "bind" });
    expectCode(
      () => parseProtocolMessage({ v: 1, id: "4", type: "invoke", call_id: "c", tool: "find", arguments: {}, binding: unassigned }),
      "invalid_binding",
    );
    expectCode(() => parseProtocolMessage({ v: 1, type: "stop", binding: { ...binding, binding_id: "" } }), "invalid_binding");
  });

  it("never lets bind pre-decide external-origin approval", () => {
    for (const approval of ["approved", "denied", "pending"]) {
      expectCode(
        () => parseProtocolMessage({ v: 1, id: "2", type: "bind", binding: { ...binding, external_origin_approval: approval } }),
        "invalid_binding",
      );
    }
    expect(
      parseProtocolMessage({ v: 1, id: "2", type: "bind", binding: { ...binding, external_origin_approval: "not_required" } }),
    ).toMatchObject({ type: "bind" });
  });

  it("rejects other versions with unsupported_version", () => {
    expectCode(() => parseProtocolMessage({ v: 2, id: "1", type: "hello", extension_version: "1", browser: "chrome" }), "unsupported_version");
    expectCode(() => parseProtocolMessage({ v: 0, type: "stop", binding }), "unsupported_version");
  });

  it("rejects non-objects and missing version as bad_json", () => {
    for (const input of [null, 1, "x", [], { type: "stop", binding }, { v: "1", type: "stop", binding }]) {
      expectCode(() => parseProtocolMessage(input), "bad_json");
    }
  });

  it("rejects unknown types with unknown_type", () => {
    expectCode(() => parseProtocolMessage({ v: 1, id: "1", type: "ping" }), "unknown_type");
    expectCode(() => parseProtocolMessage({ v: 1, id: "1" }), "unknown_type");
  });

  it.each(valid.map((m) => [m.type, m] as const))("rejects unknown keys on %s", (_type, message) => {
    expectCode(() => parseProtocolMessage({ ...message, extra: true }), "bad_json");
  });

  it("rejects malformed fields", () => {
    expectCode(() => parseProtocolMessage({ v: 1, type: "hello", extension_version: "1", browser: "chrome" }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, id: "1", type: "hello", extension_version: "1", browser: "safari" }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, id: "1", type: "hello", extension_version: "1", browser: "chrome", host_version: "1" }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, id: "1", type: "hello", host_version: "1", protocol_version: 2, daemon_connected: true }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, id: "3", type: "unbind", binding_id: "" }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, id: "4", type: "invoke", call_id: "c", tool: "navigate", arguments: [], binding }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, id: "4", type: "result", outcome: "maybe", binding }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, id: "4", type: "result", outcome: "ok", binding }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, id: "4", type: "result", outcome: "approval_request", binding }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, id: "4", type: "result", outcome: "ok", result: {}, error: { code: "x", message: "y" } }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, type: "event", event: "tab_moved", binding }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, id: "4", type: "error", code: "teapot", message: "x" }), "bad_json");
    expectCode(() => parseProtocolMessage({ v: 1, id: "4", type: "invoke", call_id: "c", tool: "navigate", arguments: { n: Number.NaN }, binding }), "bad_json");
  });

  it("maps tool problems to tool_unavailable or bad_json", () => {
    const base = { v: 1, id: "4", type: "invoke", call_id: "c", arguments: {}, binding };
    expectCode(() => parseProtocolMessage({ ...base, tool: "download_file" }), "tool_unavailable");
    expectCode(() => parseProtocolMessage({ ...base, tool: 7 }), "bad_json");
  });

  it("requires a valid binding where the protocol carries one", () => {
    expectCode(() => parseProtocolMessage({ v: 1, id: "4", type: "invoke", call_id: "c", tool: "find", arguments: {} }), "invalid_binding");
    expectCode(() => parseProtocolMessage({ v: 1, type: "stop", binding: { ...binding, origin: "https://a.test/path" } }), "invalid_binding");
    expectCode(() => parseProtocolMessage({ v: 1, type: "event", event: "tab_closed", binding: { ...binding, extra: 1 } }), "invalid_binding");
  });
});

describe("parseJsonMessage", () => {
  it("parses JSON text", () => {
    expect(parseJsonMessage('{"v":1,"type":"stop","binding":' + JSON.stringify(binding) + "}")).toEqual({
      v: 1, type: "stop", binding,
    });
  });

  it("rejects invalid JSON and oversized text by UTF-8 bytes", () => {
    expectCode(() => parseJsonMessage("{nope"), "bad_json");
    const multibyte = "é".repeat(MAX_FRAME_BYTES / 2 + 1);
    expect(multibyte.length).toBeLessThan(MAX_FRAME_BYTES);
    expectCode(() => parseJsonMessage(multibyte), "frame_too_large");
  });
});

describe("encodeNativeFrame", () => {
  it("prefixes a little-endian length to the UTF-8 JSON", () => {
    const message: ProtocolMessage = { v: 1, id: "1", type: "hello", extension_version: "1.0.0", browser: "firefox" };
    const frame = encodeNativeFrame(message);
    const length = new DataView(frame.buffer, frame.byteOffset).getUint32(0, true);
    expect(length).toBe(frame.length - 4);
    expect(JSON.parse(new TextDecoder().decode(frame.subarray(4)))).toEqual(message);
  });

  it("refuses to encode invalid or oversized messages", () => {
    expectCode(() => encodeNativeFrame({ v: 1, type: "stop" } as unknown as ProtocolMessage), "invalid_binding");
    const huge: ProtocolMessage = {
      v: 1, id: "4", type: "invoke", call_id: "c", tool: "javascript_tool",
      arguments: { text: "x".repeat(MAX_FRAME_BYTES) }, binding,
    };
    expectCode(() => encodeNativeFrame(huge), "frame_too_large");
  });

  it("accepts a payload exactly at the cap", () => {
    const empty: ProtocolMessage = { v: 1, id: "4", type: "invoke", call_id: "c", tool: "find", arguments: { t: "" }, binding };
    const overhead = encodeNativeFrame(empty).length - 4;
    const exact: ProtocolMessage = { ...empty, arguments: { t: "x".repeat(MAX_FRAME_BYTES - overhead) } };
    expect(encodeNativeFrame(exact).length).toBe(MAX_FRAME_BYTES + 4);
  });
});

describe("NativeFrameDecoder", () => {
  const messages: ProtocolMessage[] = [
    { v: 1, id: "1", type: "hello", host_version: "0.1.0", protocol_version: 1, daemon_connected: false },
    { v: 1, type: "event", event: "stopped", binding },
    { v: 1, id: "9", type: "error", code: "stopped", message: "ünïcödé ✓", binding },
  ];
  const stream = (() => {
    const frames = messages.map(encodeNativeFrame);
    const out = new Uint8Array(frames.reduce((n, f) => n + f.length, 0));
    let offset = 0;
    for (const f of frames) {
      out.set(f, offset);
      offset += f.length;
    }
    return out;
  })();

  it("decodes several frames from one chunk", () => {
    expect(new NativeFrameDecoder().push(stream)).toEqual(messages);
  });

  it("decodes across every chunk boundary, including inside the header and multibyte chars", () => {
    for (let split = 0; split <= stream.length; split++) {
      const decoder = new NativeFrameDecoder();
      const out = [...decoder.push(stream.subarray(0, split)), ...decoder.push(stream.subarray(split))];
      expect(out).toEqual(messages);
    }
  });

  it("decodes byte-by-byte", () => {
    const decoder = new NativeFrameDecoder();
    const out: ProtocolMessage[] = [];
    for (const byte of stream) out.push(...decoder.push(Uint8Array.of(byte)));
    expect(out).toEqual(messages);
  });

  it("rejects an oversized length from the header alone, before any payload", () => {
    const header = new Uint8Array(4);
    new DataView(header.buffer).setUint32(0, MAX_FRAME_BYTES + 1, true);
    expectCode(() => new NativeFrameDecoder().push(header), "frame_too_large");
    new DataView(header.buffer).setUint32(0, 0xffffffff, true);
    expectCode(() => new NativeFrameDecoder().push(header), "frame_too_large");
  });

  it("rejects a zero-length frame", () => {
    expectCode(() => new NativeFrameDecoder().push(new Uint8Array(4)), "bad_json");
  });

  it("rejects invalid UTF-8 and invalid JSON payloads", () => {
    expectCode(() => new NativeFrameDecoder().push(frameOf(Uint8Array.of(0x7b, 0xff, 0x7d))), "bad_json");
    expectCode(() => new NativeFrameDecoder().push(frameOf(utf8("{nope"))), "bad_json");
    expectCode(() => new NativeFrameDecoder().push(frameOf(utf8('{"v":2,"type":"stop"}'))), "unsupported_version");
  });

  it("stays failed after a protocol error", () => {
    const decoder = new NativeFrameDecoder();
    expectCode(() => decoder.push(frameOf(utf8("{nope"))), "bad_json");
    expectCode(() => decoder.push(stream), "bad_json");
  });
});

describe("isJsonValue (F365)", () => {
  const nested = (depth: number): unknown => {
    let value: unknown = "leaf";
    for (let index = 0; index < depth; index += 1) value = { next: value };
    return value;
  };

  it("handles wide arrays iteratively without RangeError", () => {
    const wide = Array.from({ length: 50_000 }, (_, i) => i);
    expect(() => isJsonValue(wide)).not.toThrow();
    expect(isJsonValue(wide)).toBe(true);
    expect(parseJsonMessage(JSON.stringify({ v: 1, id: "4", type: "result", outcome: "ok", result: wide })))
      .toMatchObject({ type: "result", outcome: "ok" });
  });

  it("accepts depth <= MAX_JSON_DEPTH (128) and rejects deeper nesting", () => {
    expect(MAX_JSON_DEPTH).toBe(128);
    expect(isJsonValue(nested(MAX_JSON_DEPTH))).toBe(true);
    expect(isJsonValue(nested(MAX_JSON_DEPTH + 1))).toBe(false);
    expectCode(
      () => parseProtocolMessage({
        v: 1, id: "4", type: "result", outcome: "ok", result: nested(MAX_JSON_DEPTH + 1) as never,
      }),
      "bad_json",
    );
    let arrays: unknown = "leaf";
    for (let index = 0; index < MAX_JSON_DEPTH + 1; index += 1) arrays = [arrays];
    expect(isJsonValue(arrays)).toBe(false);
  });

  it("rejects non-JSON values (undefined, NaN, Infinity, class instances)", () => {
    expect(isJsonValue(undefined)).toBe(false);
    expect(isJsonValue(Number.NaN)).toBe(false);
    expect(isJsonValue(Number.POSITIVE_INFINITY)).toBe(false);
    expect(isJsonValue(new Date())).toBe(false);
    expect(isJsonValue({ ok: [true, null, 1.5, "s"] })).toBe(true);
  });
});

describe("extractBoundIdFromResult", () => {
  const ok = (fields: Partial<ResultMessage>): ResultMessage =>
    ({ v: 1, type: "result", outcome: "ok", ...fields }) as ResultMessage;

  it("reads binding.binding_id, receipt.binding_id and nested receipt.result.id", () => {
    expect(extractBoundIdFromResult(ok({ binding: { ...binding, binding_id: "b-binding" } }))).toBe("b-binding");
    expect(extractBoundIdFromResult(ok({ receipt: { binding_id: "b-receipt" } }))).toBe("b-receipt");
    expect(
      extractBoundIdFromResult({
        v: 1,
        type: "result",
        outcome: "ok",
        receipt: { result: { id: "b-ref", kind: "Binding" } },
      }),
    ).toBe("b-ref");
  });

  it("prefers binding.binding_id over receipt and handles absent/empty ids", () => {
    expect(
      extractBoundIdFromResult(ok({
        binding: { ...binding, binding_id: "b-binding" },
        receipt: { binding_id: "b-receipt" },
      })),
    ).toBe("b-binding");
    expect(extractBoundIdFromResult(ok({ result: { ok: true } }))).toBeNull();
    expect(extractBoundIdFromResult(ok({ receipt: {} }))).toBeNull();
    expect(extractBoundIdFromResult(ok({ binding: { ...binding, binding_id: "" } }))).toBeNull();
    expect(extractBoundIdFromResult(ok({ receipt: { result: { id: "" } } }))).toBeNull();
    expect(extractBoundIdFromResult(ok({ receipt: { result: "not-an-object" } }))).toBeNull();
  });

  it("returns null for non-ok results that do not carry a binding", () => {
    const errorResult: ResultMessage = {
      v: 1, type: "result", outcome: "error", error: { code: "bad_json", message: "nope" },
    };
    expect(extractBoundIdFromResult(errorResult)).toBeNull();
    const approval: ResultMessage = {
      v: 1, type: "result", outcome: "approval_request", approval_request: { id: "r1" },
    };
    expect(extractBoundIdFromResult(approval)).toBeNull();
  });
});

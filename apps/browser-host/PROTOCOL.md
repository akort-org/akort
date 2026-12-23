# Akort browser host protocol (v1, frozen)

The contract between `akort-browser-host` and the Chrome/Firefox extension. The host is the only
process the browser launches; it bridges the extension to `akortd` and never opens a localhost port.
Message shapes mirror `proto/akort/v1/browser.proto` (`BrowserTabBinding`, `BrowserTool`,
`BrowserToolRequest`, `BrowserToolResponse`).

## Framing

- Both directions use browser Native Messaging framing: a 4-byte little-endian unsigned length
  followed by that many UTF-8 JSON bytes. One JSON object per frame.
- A frame payload is capped at 1 MiB (`1048576` bytes). A larger length or payload is a protocol
  error; the host responds with an `error` frame (`code: "frame_too_large"`) and closes.
- Messages are strict JSON objects. Unknown fields are rejected (forward compatibility comes only
  from bumping `v`).

## Envelope

Every message has:

| field   | type   | notes |
| ------- | ------ | ----- |
| `v`     | number | protocol version, currently `1`. A host seeing another version replies `error` with `code: "unsupported_version"` and closes. |
| `type`  | string | one of `hello`, `bind`, `unbind`, `invoke`, `result`, `event`, `stop`, `error`. |
| `id`    | string \| null | request correlation id, present on requests and their direct replies. |

### Identity tuple

Every call carries the full binding identity so a changed tab, frame, document or origin is never
inherited. Fields match `akort.v1.BrowserTabBinding`:

| field             | proto field       | notes |
| ----------------- | ----------------- | ----- |
| `binding_id`      | `ref` (id)        | assigned by the daemon on `bind`, echoed on calls. |
| `actor_id`        | `actor_id`        | |
| `mission_id`      | `mission_id`      | |
| `profile_id`      | `profile_id`      | browser profile the tab lives in. |
| `tab_id`          | `tab_id`          | browser tab id, as a string. |
| `frame_id`        | `frame_id`        | top-level frame is `"0"`. |
| `document_id`     | `document_id`     | browser document id for the current navigation. |
| `origin`          | `origin`          | serialized origin (`scheme://host[:port]`). |
| `attachment`      | `attachment`      | optional: `"akort_tab_group"` \| `"user_attached"`. |

External-origin approval (`external_origin_approval`: `not_required` | `pending` | `approved` |
`denied`) is reported on binding records and `event` updates; a call against an origin outside the
binding pauses on the daemon side and surfaces as a `result` with an `approval_request` reference.

## Messages

### `hello` (extension → host)

```json
{"v":1,"id":"1","type":"hello","extension_version":"1.2.3","browser":"chrome"}
```

Reply `hello` includes `host_version`, `protocol_version: 1`, and `daemon_connected` (boolean).
Loose tabs (not bound yet) may send calls only after `hello`.

### `bind` (extension → host)

```json
{"v":1,"id":"2","type":"bind","binding":{ ...identity tuple... }}
```

The identity tuple is used as the full grant. Host forwards `BindTab` to `akortd`. Reply is a
`result` carrying the daemon `receipt` (or `error`).

### `unbind` (extension → host)

```json
{"v":1,"id":"3","type":"unbind","binding_id":"..."}
```

Host forwards `UnbindTab`. Reply is a `result` with the receipt (or `error`).

### `invoke` (extension → host, or host → extension for page-side tools)

```json
{"v":1,"id":"4","type":"invoke","call_id":"...","tool":"navigate","arguments":{...},
 "binding":{ ...identity tuple... }}
```

- `tool` is the lowercased `BrowserTool` enum name without the `BROWSER_TOOL_` prefix:
  `tabs_context`, `tabs_create`, `navigate`, `resize_window`, `read_page`, `find`,
  `get_page_text`, `screenshot`, `computer`, `form_input`, `javascript_tool`, `upload_image`,
  `read_console_messages`, `read_network_requests`, `clip_capture`, `gif_capture`.
- `arguments` is the JSON object matching the tool's MCP input schema (serialized to
  `BrowserToolRequest.arguments_json`).
- The daemon result comes back as `result` or `error`.

### `result` (host → extension, and extension → host for host-issued invokes)

```json
{"v":1,"id":"4","type":"result","call_id":"...","outcome":"ok","result":{...},
 "attachments":[...],"binding":{ ...identity tuple... }}
```

- `outcome` is one of `"ok"` (`result` holds the tool's JSON result), `"error"` (see `error`
  frame instead when the request itself failed), or `"approval_request"` (`approval_request` holds
  the `Ref` of the `NeedsYou` `OwnerRequest`).
- `call_id`, `binding` (with `frame_id`, `document_id`, `origin`) are echoed so a stale caller can
  detect a changed tab/document.

### `event` (either direction)

```json
{"v":1,"type":"event","event":"tab_changed","binding":{ ...identity tuple... },"detail":{...}}
```

Events: `tab_changed` (tab/frame/document/origin changed; prior binding no longer valid for
calls), `tab_closed`, `approval_updated`, `stopped` (user pressed the in-tab Stop banner).
`binding` carries the post-change identity.

### `stop` (either direction)

```json
{"v":1,"type":"stop","binding":{ ...identity tuple... }}
```

Extension → host halts any in-flight agent call for the binding (aborts the page-side work);
host → extension asks the content script to unwind an in-flight tool call. No `id` required; the
host acknowledges an extension `stop` with `result` `{"stopped": true}`.

### `error` (either direction)

```json
{"v":1,"id":"4","type":"error","code":"invalid_binding","message":"...","binding":{...}}
```

Codes: `bad_json`, `frame_too_large`, `unsupported_version`, `unknown_type`, `invalid_binding`,
`not_bound`, `identity_mismatch`, `tool_unavailable`, `approval_denied`, `daemon_unavailable`,
`stopped`, `internal`.

## Versioning

`v` is the protocol version. Field additions require a new `v`; `v: 1` is frozen once the
extension builds against a fake host implementing these frames. `proto/akort/v1/browser.proto`
remains the authority for the daemon-side gRPC contract; field names above map 1:1 to its messages.

// SPDX-License-Identifier: AGPL-3.0-only
import type { BrowserPlatform, NativePort } from "./platform";
import {
  NATIVE_HOST_NAME,
  ProtocolError,
  bindingIdentitiesEqual,
  parseJsonMessage,
  parseProtocolMessage,
  type BindRequestBinding,
  type BindingIdentity,
  type BrowserTool,
  type ErrorMessage,
  type EventMessage,
  type EventName,
  type HelloReply,
  type InvokeMessage,
  type JsonObject,
  type ProtocolMessage,
  type ResultMessage,
  type StopMessage,
} from "./protocol";

export type NativeClientPlatform = Pick<BrowserPlatform, "browser" | "extensionVersion" | "connectNative">;

export interface NativeMessagingOptions {
  onInvoke?: (msg: InvokeMessage) => Promise<ResultMessage | ErrorMessage>;
  onHostStop?: (msg: StopMessage) => void;
  onHostEvent?: (msg: EventMessage) => void;
  onProtocolError?: (error: ProtocolError) => void;
  // Final revocation check, run immediately before a result frame is posted.
  shouldSendReply?: (invoke: InvokeMessage, reply: ResultMessage) => boolean;
}

type Pending =
  | { kind: "hello"; resolve: (reply: HelloReply) => void; reject: (error: ProtocolError) => void }
  | { kind: "request"; resolve: (reply: ResultMessage) => void; reject: (error: ProtocolError) => void };

interface Connection {
  port: NativePort;
  hello: Promise<HelloReply>;
  reply: HelloReply | null;
  unsubscribe: Array<() => void>;
}

const unavailable = (why: string) => new ProtocolError("daemon_unavailable", why);

function asProtocolError(error: unknown): ProtocolError {
  return error instanceof ProtocolError ? error : new ProtocolError("internal", error instanceof Error ? error.message : String(error));
}

export class NativeMessagingClient {
  readonly #platform: NativeClientPlatform;
  readonly #options: NativeMessagingOptions;
  readonly #pending = new Map<string, Pending>();
  readonly #disconnectListeners = new Set<(error?: string) => void>();
  #connection: Connection | null = null;
  #nextId = 1;

  constructor(platform: NativeClientPlatform, options: NativeMessagingOptions = {}) {
    this.#platform = platform;
    this.#options = options;
  }

  connect(): Promise<HelloReply> {
    if (this.#connection) return this.#connection.hello;
    const port = this.#platform.connectNative(NATIVE_HOST_NAME);
    const id = this.#allocateId();
    const hello = new Promise<HelloReply>((resolve, reject) => this.#pending.set(id, { kind: "hello", resolve, reject }));
    const connection: Connection = { port, hello, reply: null, unsubscribe: [] };
    this.#connection = connection;
    connection.unsubscribe.push(
      port.onMessage((raw) => this.#receive(connection, raw)),
      port.onDisconnect((error) => this.#teardown(connection, error ?? "native host disconnected")),
    );
    hello.then(
      (reply) => {
        if (this.#connection === connection) connection.reply = reply;
      },
      () => {
        if (this.#connection === connection) {
          port.disconnect();
          this.#teardown(connection, undefined);
        }
      },
    );
    try {
      this.#post(connection, {
        v: 1,
        id,
        type: "hello",
        extension_version: this.#platform.extensionVersion,
        browser: this.#platform.browser,
      });
    } catch (error) {
      this.#pending.get(id)?.reject(asProtocolError(error));
      this.#pending.delete(id);
    }
    return hello;
  }

  isConnected(): boolean {
    return this.#connection?.reply != null;
  }

  isDaemonConnected(): boolean {
    return this.#connection?.reply?.daemon_connected === true;
  }

  onDisconnect(cb: (error?: string) => void): () => void {
    this.#disconnectListeners.add(cb);
    return () => this.#disconnectListeners.delete(cb);
  }

  disconnect(): void {
    const connection = this.#connection;
    if (!connection) return;
    connection.port.disconnect();
    this.#teardown(connection, undefined);
  }

  sendBind(binding: BindRequestBinding): Promise<ResultMessage> {
    return this.#request((id) => ({ v: 1, id, type: "bind", binding }));
  }

  sendUnbind(bindingId: string): Promise<ResultMessage> {
    return this.#request((id) => ({ v: 1, id, type: "unbind", binding_id: bindingId }));
  }

  async sendInvoke(callId: string, tool: BrowserTool, args: JsonObject, binding: BindingIdentity): Promise<ResultMessage> {
    const reply = await this.#request((id) => ({ v: 1, id, type: "invoke", call_id: callId, tool, arguments: args, binding }));
    if (reply.binding === undefined || !bindingIdentitiesEqual(binding, reply.binding)) {
      throw new ProtocolError("identity_mismatch", "invoke result omitted or mismatched binding identity", binding);
    }
    if (reply.call_id !== callId) {
      throw new ProtocolError("identity_mismatch", `invoke reply does not echo call ${callId}`, binding);
    }
    return reply;
  }

  // Posts synchronously so local revocation never waits on the host; the promise only reports the ack.
  sendStop(binding: BindingIdentity): Promise<ResultMessage> {
    return this.#request((id) => ({ v: 1, id, type: "stop", binding }));
  }

  sendEvent(event: EventName, binding: BindingIdentity, detail?: JsonObject): void {
    const message: EventMessage = { v: 1, type: "event", event, binding };
    if (detail !== undefined) message.detail = detail;
    this.#post(this.#ready(), message);
  }

  #ready(): Connection {
    const connection = this.#connection;
    if (!connection?.reply) throw unavailable("native host handshake has not completed");
    return connection;
  }

  #request(build: (id: string) => ProtocolMessage): Promise<ResultMessage> {
    try {
      const connection = this.#ready();
      const id = this.#allocateId();
      const message = build(id);
      const reply = new Promise<ResultMessage>((resolve, reject) => this.#pending.set(id, { kind: "request", resolve, reject }));
      try {
        this.#post(connection, message);
      } catch (error) {
        this.#pending.delete(id);
        throw error;
      }
      return reply;
    } catch (error) {
      return Promise.reject(asProtocolError(error));
    }
  }

  #allocateId(): string {
    return String(this.#nextId++);
  }

  // parseJsonMessage enforces MAX_FRAME_BYTES on the UTF-8 payload and the frozen message shape.
  #post(connection: Connection, message: ProtocolMessage): void {
    const checked = parseJsonMessage(JSON.stringify(message));
    try {
      connection.port.postMessage(checked);
    } catch (error) {
      throw unavailable(`native port rejected message: ${asProtocolError(error).message}`);
    }
  }

  #reply(connection: Connection, message: ProtocolMessage): void {
    try {
      this.#post(connection, message);
    } catch (error) {
      this.#options.onProtocolError?.(asProtocolError(error));
    }
  }

  #receive(connection: Connection, raw: unknown): void {
    if (this.#connection !== connection) return;
    let message: ProtocolMessage;
    try {
      message = parseProtocolMessage(raw);
    } catch (error) {
      const failure = asProtocolError(error);
      const rawId = typeof raw === "object" && raw !== null ? (raw as { id?: unknown }).id : undefined;
      const reply: ErrorMessage = { v: 1, type: "error", code: failure.code, message: failure.message };
      if (typeof rawId === "string" && rawId.length > 0) reply.id = rawId;
      this.#reply(connection, reply);
      this.#options.onProtocolError?.(failure);
      return;
    }

    if (!connection.reply && (message.type === "invoke" || message.type === "stop" || message.type === "event")) {
      if (message.type === "invoke") {
        this.#reply(connection, { v: 1, id: message.id, type: "error", code: "not_bound", message: "Handshake not completed" });
      }
      this.#options.onProtocolError?.(new ProtocolError("not_bound", `host sent "${message.type}" before the hello handshake`));
      return;
    }

    switch (message.type) {
      case "invoke":
        void this.#dispatchInvoke(connection, message);
        return;
      case "stop":
        this.#handleHostStop(connection, message);
        return;
      case "event":
        this.#options.onHostEvent?.(message);
        return;
      case "hello":
      case "result":
      case "error":
        this.#settle(message);
        return;
      default:
        this.#reply(connection, {
          v: 1,
          id: message.id,
          type: "error",
          code: "unknown_type",
          message: `host may not send "${message.type}"`,
        });
        this.#options.onProtocolError?.(new ProtocolError("unknown_type", `unexpected "${message.type}" from host`));
    }
  }

  #settle(message: ProtocolMessage): void {
    const id = message.id;
    const pending = typeof id === "string" ? this.#pending.get(id) : undefined;
    if (!pending || typeof id !== "string") {
      const unmatched =
        message.type === "error"
          ? new ProtocolError(message.code, message.message, message.binding)
          : new ProtocolError("bad_json", `unmatched ${message.type} reply ${String(id)}`);
      this.#options.onProtocolError?.(unmatched);
      return;
    }
    this.#pending.delete(id);
    if (message.type === "error") {
      pending.reject(new ProtocolError(message.code, message.message, message.binding));
    } else if (pending.kind === "hello" && message.type === "hello" && "host_version" in message) {
      pending.resolve(message);
    } else if (pending.kind === "request" && message.type === "result") {
      pending.resolve(message);
    } else {
      pending.reject(new ProtocolError("bad_json", `unexpected ${message.type} reply to request ${id}`));
    }
  }

  async #dispatchInvoke(connection: Connection, msg: InvokeMessage): Promise<void> {
    const echo = { id: msg.id, binding: msg.binding };
    let reply: ResultMessage | ErrorMessage;
    try {
      if (!this.#options.onInvoke) throw new ProtocolError("tool_unavailable", `no page-side handler for ${msg.tool}`);
      const handled = await this.#options.onInvoke(msg);
      reply = handled.type === "result" ? { ...handled, ...echo, call_id: msg.call_id } : { ...handled, ...echo };
    } catch (error) {
      const failure = asProtocolError(error);
      reply = { v: 1, type: "error", code: failure.code, message: failure.message, ...echo };
    }
    if (reply.type === "result" && this.#options.shouldSendReply && !this.#options.shouldSendReply(msg, reply)) {
      reply = { v: 1, type: "error", code: "stopped", message: "binding was revoked before the result was sent", ...echo };
    }
    if (this.#connection !== connection) return;
    try {
      this.#post(connection, reply);
    } catch (error) {
      const failure = asProtocolError(error);
      if (failure.code === "frame_too_large" && reply.type === "result") {
        this.#reply(connection, { v: 1, type: "error", code: "frame_too_large", message: "Tool result exceeds 1 MiB frame limit", ...echo });
      }
      this.#options.onProtocolError?.(failure);
    }
  }

  #handleHostStop(connection: Connection, msg: StopMessage): void {
    try {
      this.#options.onHostStop?.(msg);
    } finally {
      this.#reply(connection, { v: 1, id: msg.id ?? null, type: "result", outcome: "ok", stopped: true, binding: msg.binding });
    }
  }

  #teardown(connection: Connection, error: string | undefined): void {
    if (this.#connection !== connection) return;
    this.#connection = null;
    for (const unsubscribe of connection.unsubscribe) unsubscribe();
    const pending = [...this.#pending.values()];
    this.#pending.clear();
    const reason = unavailable(error ?? "native host connection closed");
    for (const request of pending) request.reject(reason);
    for (const listener of this.#disconnectListeners) listener(error);
  }
}

// SPDX-License-Identifier: AGPL-3.0-only
// Shared stdio Native Messaging test helpers: spawns tests/fake-host-bin.mjs over real pipes with 4-byte LE frames.

import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { NativeFrameDecoder, encodeNativeFrame } from "../src/core/protocol";
import type { NativePort } from "../src/core/platform";

const TESTS_DIR = path.dirname(fileURLToPath(import.meta.url));
export const FAKE_HOST_BIN = path.join(TESTS_DIR, "fake-host-bin.mjs");

export interface SpawnFakeHostOptions {
  scriptPath?: string;
  args?: string[];
  env?: NodeJS.ProcessEnv;
}

export interface ControlError {
  code: string;
  message: string;
}

export interface ControlSnapshot {
  hello_received: boolean;
  bind_counter: number;
  bind_mode: "binding" | "receipt_result_id";
  held_bind: { id: string; binding_id: string } | null;
  invalid_replies: Array<{ type: string; id: unknown; code: string; message: string; response: Record<string, unknown> }>;
  bindings: Array<{ state: string; binding: Record<string, unknown> }>;
  transcript: Array<Record<string, unknown>>;
}

export interface ControlResponse {
  id?: string;
  ok?: boolean;
  error?: ControlError;
  snapshot?: ControlSnapshot;
  host_id?: string;
  call_id?: string;
}

export interface HostInvokeReplyEvent {
  event: "host_invoke_reply";
  call_id: string;
  response_type: string;
  outcome: string | null;
  code: string | null;
  response: Record<string, unknown>;
}

export interface TranscriptEvent {
  event: "transcript";
  entry: Record<string, unknown>;
}

export interface InvalidReplyEvent {
  event: "invalid_reply";
  code: string;
  message: string;
  response: Record<string, unknown>;
}

export type ControlEvent = HostInvokeReplyEvent | TranscriptEvent | InvalidReplyEvent;

interface EventWaiter {
  predicate: (event: ControlEvent) => boolean;
  resolve: (event: ControlEvent) => void;
  timer: ReturnType<typeof setTimeout>;
}

class ControlChannel {
  readonly #write: (line: string) => void;
  #buffer = "";
  #nextId = 0;
  readonly #pending = new Map<string, (response: ControlResponse) => void>();
  readonly #eventWaiters: EventWaiter[] = [];
  readonly #bufferedEvents: ControlEvent[] = [];

  constructor(write: (line: string) => void) {
    this.#write = write;
  }

  push(chunk: Buffer | string): void {
    this.#buffer += chunk.toString();
    let newline = this.#buffer.indexOf("\n");
    while (newline >= 0) {
      const line = this.#buffer.slice(0, newline);
      this.#buffer = this.#buffer.slice(newline + 1);
      newline = this.#buffer.indexOf("\n");
      if (line.trim().length > 0) this.#handleLine(line);
    }
  }

  request(message: Record<string, unknown>, timeoutMs = 5_000): Promise<ControlResponse> {
    this.#nextId += 1;
    const id = `test-control-${this.#nextId}`;
    return new Promise<ControlResponse>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.#pending.delete(id);
        reject(new Error(`timed out waiting for fake host control reply to ${JSON.stringify(message)}`));
      }, timeoutMs);
      this.#pending.set(id, (response) => {
        clearTimeout(timer);
        resolve(response);
      });
      this.#write(`${JSON.stringify({ ...message, id })}\n`);
    });
  }

  waitForEvent(predicate: (event: ControlEvent) => boolean, timeoutMs = 5_000): Promise<ControlEvent> {
    const bufferedIndex = this.#bufferedEvents.findIndex(predicate);
    if (bufferedIndex >= 0) {
      const [event] = this.#bufferedEvents.splice(bufferedIndex, 1);
      if (event) return Promise.resolve(event);
    }
    return new Promise<ControlEvent>((resolve, reject) => {
      const waiter: EventWaiter = {
        predicate,
        resolve,
        timer: setTimeout(() => {
          const index = this.#eventWaiters.indexOf(waiter);
          if (index >= 0) this.#eventWaiters.splice(index, 1);
          reject(new Error(`timed out waiting for fake host control event; buffered=${JSON.stringify(this.#bufferedEvents)}`));
        }, timeoutMs),
      };
      this.#eventWaiters.push(waiter);
    });
  }

  #handleLine(line: string): void {
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch {
      return;
    }
    if (typeof parsed !== "object" || parsed === null) return;
    const message = parsed as Record<string, unknown>;
    if (typeof message.id === "string" && this.#pending.has(message.id)) {
      const resolve = this.#pending.get(message.id);
      this.#pending.delete(message.id);
      resolve?.(message as ControlResponse);
      return;
    }
    if (typeof message.event !== "string") return;
    const event = message as unknown as ControlEvent;
    const index = this.#eventWaiters.findIndex((waiter) => waiter.predicate(event));
    if (index < 0) {
      this.#bufferedEvents.push(event);
      return;
    }
    const [waiter] = this.#eventWaiters.splice(index, 1);
    if (!waiter) return;
    clearTimeout(waiter.timer);
    waiter.resolve(event);
  }
}

export class StdioNativePort implements NativePort {
  readonly #child: ChildProcessWithoutNullStreams;
  readonly #decoder = new NativeFrameDecoder();
  readonly #control: ControlChannel;
  readonly #messageListeners = new Set<(msg: unknown) => void>();
  readonly #disconnectListeners = new Set<(error?: string) => void>();
  #disconnected = false;
  #stderr = "";
  #decoderFailed = false;

  constructor(options: SpawnFakeHostOptions = {}) {
    const scriptPath = options.scriptPath ?? FAKE_HOST_BIN;
    const args = [...(options.args ?? []), "--control-fd", "3"];
    this.#child = spawn(process.execPath, [scriptPath, ...args], {
      stdio: ["pipe", "pipe", "pipe", "pipe"],
      env: options.env ?? process.env,
    });
    const controlStream = this.#child.stdio[3];
    if (!controlStream || !("write" in controlStream)) {
      throw new Error("fake host control fd 3 was not opened");
    }
    this.#control = new ControlChannel((line) => {
      controlStream.write(line);
    });
    controlStream.on("data", (chunk: Buffer | string) => {
      this.#control.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
    });
    this.#child.stderr.on("data", (chunk: Buffer | string) => {
      this.#stderr += chunk.toString();
    });
    this.#child.stdout.on("data", (chunk: Buffer | string) => {
      if (this.#decoderFailed) return;
      try {
        const bytes = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
        const messages = this.#decoder.push(new Uint8Array(bytes));
        for (const message of messages) {
          for (const listener of [...this.#messageListeners]) listener(message);
        }
      } catch (error) {
        this.#decoderFailed = true;
        const reason = error instanceof Error ? error.message : String(error);
        this.#notifyDisconnect(`fake host frame error: ${reason}`);
      }
    });
    this.#child.once("exit", (code, signal) => {
      if (this.#disconnected) return;
      const detail = this.#stderr.trim();
      const suffix = detail.length > 0 ? ` (${detail})` : "";
      const reason = signal ? `signal ${signal}` : `code ${String(code)}`;
      this.#notifyDisconnect(`fake host exited with ${reason}${suffix}`);
    });
    this.#child.on("error", (error: Error) => {
      this.#notifyDisconnect(`fake host spawn error: ${error.message}`);
    });
  }

  get child(): ChildProcessWithoutNullStreams {
    return this.#child;
  }

  get stderr(): string {
    return this.#stderr;
  }

  control(message: Record<string, unknown>): Promise<ControlResponse> {
    return this.#control.request(message);
  }

  waitForControlEvent(predicate: (event: ControlEvent) => boolean, timeoutMs = 5_000): Promise<ControlEvent> {
    return this.#control.waitForEvent(predicate, timeoutMs);
  }

  postMessage(msg: unknown): void {
    if (this.#disconnected) throw new Error("fake host port is closed");
    if (this.#child.stdin.destroyed) throw new Error("fake host stdin is closed");
    const frame = encodeNativeFrame(msg as Parameters<typeof encodeNativeFrame>[0]);
    this.#child.stdin.write(Buffer.from(frame));
  }

  disconnect(): void {
    if (this.#disconnected) return;
    this.#notifyDisconnect(undefined);
    try {
      this.#child.stdin.end();
    } catch {
      // stdin may already be closed.
    }
    if (this.#child.exitCode === null && !this.#child.killed) {
      this.#child.kill("SIGTERM");
    }
  }

  onMessage(cb: (msg: unknown) => void): () => void {
    this.#messageListeners.add(cb);
    return () => {
      this.#messageListeners.delete(cb);
    };
  }

  onDisconnect(cb: (error?: string) => void): () => void {
    this.#disconnectListeners.add(cb);
    return () => {
      this.#disconnectListeners.delete(cb);
    };
  }

  #notifyDisconnect(error: string | undefined): void {
    if (this.#disconnected) return;
    this.#disconnected = true;
    for (const listener of [...this.#disconnectListeners]) listener(error);
    this.#messageListeners.clear();
    this.#disconnectListeners.clear();
  }
}

export interface RawFrame {
  message: unknown;
  raw: string;
}

export interface RawFakeHost {
  sendRaw(payload: Uint8Array | string): void;
  sendRawWithLength(length: number, payload?: Uint8Array | string): void;
  readFrame(timeoutMs?: number): Promise<RawFrame>;
  readMessage(timeoutMs?: number): Promise<unknown>;
  waitForExit(timeoutMs?: number): Promise<{ code: number | null; signal: NodeJS.Signals | null }>;
  readonly exited: boolean;
  readonly stderr: () => string;
  close(): void;
}

interface QueuedFrame {
  raw: string;
  message: unknown;
}

// Raw framed reader for protocol-level assertions that bypass NativeFrameDecoder.
export function spawnRawFakeHost(options: SpawnFakeHostOptions = {}): RawFakeHost {
  const scriptPath = options.scriptPath ?? FAKE_HOST_BIN;
  const args = options.args ?? [];
  const child = spawn(process.execPath, [scriptPath, ...args], {
    stdio: ["pipe", "pipe", "pipe"],
    env: options.env ?? process.env,
  });
  const frames: QueuedFrame[] = [];
  const waiters: Array<(frame: RawFrame) => void> = [];
  let stderr = "";
  let buffer = Buffer.alloc(0);
  let exited = false;
  let exitInfo: { code: number | null; signal: NodeJS.Signals | null } = { code: null, signal: null };
  const exitWaiters: Array<(info: { code: number | null; signal: NodeJS.Signals | null }) => void> = [];

  const deliver = (frame: QueuedFrame) => {
    const next = waiters.shift();
    if (next) next(frame);
    else frames.push(frame);
  };

  const drain = () => {
    while (buffer.length >= 4) {
      const length = buffer.readUInt32LE(0);
      if (buffer.length < 4 + length) return;
      const payload = buffer.subarray(4, 4 + length);
      buffer = buffer.subarray(4 + length);
      const raw = payload.toString("utf8");
      deliver({ raw, message: JSON.parse(raw) as unknown });
    }
  };

  child.stdout.on("data", (chunk: Buffer | string) => {
    buffer = Buffer.concat([buffer, Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)]);
    drain();
  });
  child.stderr.on("data", (chunk: Buffer | string) => {
    stderr += chunk.toString();
  });
  child.once("exit", (code, signal) => {
    exited = true;
    exitInfo = { code, signal };
    for (const waiter of exitWaiters.splice(0)) waiter(exitInfo);
  });
  child.on("error", () => {
    exited = true;
  });

  return {
    sendRaw(payload) {
      const body = typeof payload === "string" ? Buffer.from(payload, "utf8") : Buffer.from(payload);
      const header = Buffer.alloc(4);
      header.writeUInt32LE(body.length, 0);
      child.stdin.write(Buffer.concat([header, body]));
    },
    sendRawWithLength(length, payload) {
      const header = Buffer.alloc(4);
      header.writeUInt32LE(length, 0);
      if (payload === undefined) {
        child.stdin.write(header);
        return;
      }
      const body = typeof payload === "string" ? Buffer.from(payload, "utf8") : Buffer.from(payload);
      child.stdin.write(Buffer.concat([header, body]));
    },
    readFrame(timeoutMs = 5_000) {
      const queued = frames.shift();
      if (queued) return Promise.resolve(queued);
      return new Promise<RawFrame>((resolve, reject) => {
        const timer = setTimeout(() => {
          const index = waiters.indexOf(waiter);
          if (index >= 0) waiters.splice(index, 1);
          reject(new Error(`timed out waiting for fake host frame; stderr=${JSON.stringify(stderr)}`));
        }, timeoutMs);
        const waiter = (frame: RawFrame) => {
          clearTimeout(timer);
          resolve(frame);
        };
        waiters.push(waiter);
      });
    },
    async readMessage(timeoutMs = 5_000) {
      return (await this.readFrame(timeoutMs)).message;
    },
    waitForExit(timeoutMs = 5_000) {
      if (exited) return Promise.resolve(exitInfo);
      return new Promise((resolve, reject) => {
        const timer = setTimeout(
          () => reject(new Error(`timed out waiting for fake host exit; stderr=${JSON.stringify(stderr)}`)),
          timeoutMs,
        );
        exitWaiters.push((info) => {
          clearTimeout(timer);
          resolve(info);
        });
      });
    },
    get exited() {
      return exited;
    },
    stderr: () => stderr,
    close() {
      try {
        child.stdin.end();
      } catch {
        // stdin may already be closed.
      }
      if (child.exitCode === null && !child.killed) child.kill("SIGTERM");
    },
  };
}

export function tempDirectory(prefix: string): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), `akort-${prefix}-`));
}

export function removeDirectory(dir: string): void {
  fs.rmSync(dir, { recursive: true, force: true });
}

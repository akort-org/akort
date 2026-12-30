import { normalizeCoordinationUrl } from "./connection";
import {
  NAMESPACE_PATTERN,
  type AdminEnvironments,
  type AdminOverview,
  type ErrorBody,
  type RevocationAccepted,
  type RevocationEnvelope,
  type TunnelProbeResult,
  type WakePolicy,
  type WakePolicyRequest,
  type WakePolicyResponse,
} from "./types";

export { normalizeCoordinationUrl } from "./connection";

// There is deliberately no rendezvous method: GET /v1/rendezvous/{handle} consumes the offer.
export interface CoordinationApi {
  getOverview(): Promise<AdminOverview>;
  getEnvironments(): Promise<AdminEnvironments>;
  setWakePolicy(mode: WakePolicy): Promise<WakePolicyResponse>;
  // Resolves only on 202: the envelope is stored in the namespace that the origin daemon reads.
  postRevocation(namespace: string, envelope: RevocationEnvelope): Promise<RevocationAccepted>;
  // Rejects with `signal.reason` when aborted.
  probeTunnel(signal?: AbortSignal): Promise<TunnelProbeResult>;
}

export class CoordinationApiError extends Error {
  readonly code: string;
  readonly status: number;
  readonly retryAfterSecs: number | null;

  constructor(code: string, status: number, retryAfterSecs: number | null = null) {
    super(code);
    this.name = "CoordinationApiError";
    this.code = code;
    this.status = status;
    this.retryAfterSecs = retryAfterSecs;
  }
}

export function isCoordinationApiError(value: unknown): value is CoordinationApiError {
  return value instanceof CoordinationApiError;
}

type Guard<T> = (value: unknown) => value is T;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const isString = (value: unknown): value is string => typeof value === "string";
const isCount = (value: unknown): value is number => typeof value === "number" && Number.isFinite(value);
const isWakePolicy = (value: unknown): value is WakePolicy => value === "typed" || value === "generic";

function hasFields(value: unknown, fields: Record<string, (field: unknown) => boolean>): boolean {
  return isRecord(value) && Object.entries(fields).every(([key, check]) => check(value[key]));
}

const arrayOf = (check: (item: unknown) => boolean) => (value: unknown) => Array.isArray(value) && value.every(check);

const COUNTER_KEYS = [
  "rendezvous_created",
  "rendezvous_consumed",
  "rendezvous_pending",
  "lockouts",
  "tunnel_frames",
  "tunnel_bytes",
  "wakeups",
  "revocations",
] as const;

const isOverview = ((value) =>
  hasFields(value, {
    version: isString,
    uptime_secs: isCount,
    zero_knowledge: (field) => field === true,
    wake_policy: isWakePolicy,
    counters: (field) => hasFields(field, Object.fromEntries(COUNTER_KEYS.map((key) => [key, isCount]))),
    connected_nodes: isCount,
  })) as Guard<AdminOverview>;

const isSession = (value: unknown) =>
  hasFields(value, {
    session_id: isString,
    peer_node_id: isString,
    path: (field) => field === "relay" || field === "direct",
    last_frame_ms: isCount,
  });

const isNode = (value: unknown) =>
  hasFields(value, { node_id: isString, connected_since_ms: isCount, sessions: arrayOf(isSession) });

const isEnvironment = (value: unknown) =>
  hasFields(value, {
    environment_id: isString,
    privacy_mode: (field) => field === null || isWakePolicy(field),
    push_registrations: isCount,
    revocations: isCount,
    nodes: arrayOf(isNode),
  });

const isEnvironments = ((value) => hasFields(value, { environments: arrayOf(isEnvironment) })) as Guard<AdminEnvironments>;

const isWakePolicyResponse = ((value) => hasFields(value, { wake_policy: isWakePolicy })) as Guard<WakePolicyResponse>;

const isAccepted = ((value) => hasFields(value, { accepted: (field) => field === true })) as Guard<RevocationAccepted>;

const NONCE_PATTERN = /^[A-Za-z0-9+/_-]+={0,2}$/;

function isChallengeFrame(frame: unknown): boolean {
  return hasFields(frame, {
    type: (field) => field === "challenge",
    nonce_b64: (field) => isString(field) && NONCE_PATTERN.test(field),
  });
}

function abortReason(signal: AbortSignal): unknown {
  return signal.reason ?? new DOMException("The operation was aborted.", "AbortError");
}

export interface HttpCoordinationApiOptions {
  fetch?: typeof fetch;
  webSocket?: typeof WebSocket;
  probeTimeoutMs?: number;
}

const DEFAULT_PROBE_TIMEOUT_MS = 5000;

export class HttpCoordinationApi implements CoordinationApi {
  private readonly baseUrl: string;
  private readonly adminToken: string;
  private readonly fetchImpl: typeof fetch;
  private readonly webSocketImpl: typeof WebSocket;
  private readonly probeTimeoutMs: number;

  constructor(coordinationUrl: string, adminToken: string, options: HttpCoordinationApiOptions = {}) {
    const baseUrl = normalizeCoordinationUrl(coordinationUrl);
    if (baseUrl === null) throw new TypeError("coordination_url must be a valid https (or loopback http) URL");
    this.baseUrl = baseUrl;
    this.adminToken = adminToken;
    this.fetchImpl = options.fetch ?? ((...args) => globalThis.fetch(...args));
    this.webSocketImpl = options.webSocket ?? globalThis.WebSocket;
    this.probeTimeoutMs = options.probeTimeoutMs ?? DEFAULT_PROBE_TIMEOUT_MS;
  }

  getOverview(): Promise<AdminOverview> {
    return this.request("GET", "/v1/admin/overview", { admin: true }, isOverview);
  }

  getEnvironments(): Promise<AdminEnvironments> {
    return this.request("GET", "/v1/admin/environments", { admin: true }, isEnvironments);
  }

  setWakePolicy(mode: WakePolicy): Promise<WakePolicyResponse> {
    const body: WakePolicyRequest = { mode };
    return this.request("PUT", "/v1/admin/wake-policy", { admin: true, body }, isWakePolicyResponse);
  }

  async postRevocation(namespace: string, envelope: RevocationEnvelope): Promise<RevocationAccepted> {
    if (!NAMESPACE_PATTERN.test(namespace)) throw new CoordinationApiError("invalid_namespace", 0);
    const body: RevocationEnvelope = {
      environment_id: envelope.environment_id,
      device_id: envelope.device_id,
      operator_pub_b64: envelope.operator_pub_b64,
      issued_at_ms: envelope.issued_at_ms,
      nonce_b64: envelope.nonce_b64,
      signature_b64: envelope.signature_b64,
    };
    return this.request("POST", `/v2/ns/${namespace}/revocations`, { admin: false, body, expectStatus: 202 }, isAccepted);
  }

  probeTunnel(signal?: AbortSignal): Promise<TunnelProbeResult> {
    if (signal?.aborted) return Promise.reject(abortReason(signal));
    const wsUrl = `${this.baseUrl.replace(/^http/, "ws")}/v1/tunnel`;
    const startedAt = performance.now();
    return new Promise((resolve, reject) => {
      let socket: WebSocket | null = null;
      let settled = false;
      const settle = (deliver: () => void) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        signal?.removeEventListener("abort", onAbort);
        if (socket !== null) {
          socket.onmessage = null;
          socket.onerror = null;
          socket.onclose = null;
          try {
            socket.close(1000);
          } catch {
            // already closed
          }
        }
        deliver();
      };
      const fail = (error: string) => settle(() => resolve({ reachable: false, latency_ms: null, error }));
      const onAbort = () => settle(() => reject(abortReason(signal!)));
      const timer = setTimeout(() => fail("timeout"), this.probeTimeoutMs);
      signal?.addEventListener("abort", onAbort, { once: true });
      try {
        socket = new this.webSocketImpl(wsUrl);
      } catch {
        fail("socket_error");
        return;
      }
      socket.onmessage = (event) => {
        let frame: unknown = null;
        try {
          frame = JSON.parse(String(event.data));
        } catch {
          // non-JSON frame is a protocol error
        }
        if (!isChallengeFrame(frame)) {
          fail("unexpected_frame");
          return;
        }
        const latency = Math.round(performance.now() - startedAt);
        settle(() => resolve({ reachable: true, latency_ms: latency, error: null }));
      };
      socket.onerror = () => fail("socket_error");
      socket.onclose = () => fail("closed_before_challenge");
    });
  }

  private async request<T>(
    method: "GET" | "PUT" | "POST",
    path: string,
    options: { admin: boolean; body?: unknown; expectStatus?: number },
    guard: Guard<T>,
  ): Promise<T> {
    if (path.startsWith("/v1/rendezvous")) {
      throw new TypeError("rendezvous routes are never called from the portal");
    }
    const headers: Record<string, string> = { Accept: "application/json" };
    if (options.admin) {
      if (this.adminToken === "") throw new CoordinationApiError("missing_admin_token", 0);
      headers.Authorization = `Bearer ${this.adminToken}`;
    }
    let body: string | undefined;
    if (options.body !== undefined) {
      headers["Content-Type"] = "application/json";
      body = JSON.stringify(options.body);
    }
    let response: Response;
    try {
      response = await this.fetchImpl(`${this.baseUrl}${path}`, { method, headers, body, redirect: "error" });
    } catch {
      throw new CoordinationApiError("network_error", 0);
    }
    if (!response.ok) throw await toApiError(response);
    if (options.expectStatus !== undefined && response.status !== options.expectStatus) {
      throw new CoordinationApiError("invalid_response", response.status);
    }
    let parsed: unknown;
    try {
      parsed = await response.json();
    } catch {
      throw new CoordinationApiError("invalid_response", response.status);
    }
    if (!guard(parsed)) throw new CoordinationApiError("invalid_response", response.status);
    return parsed;
  }
}

async function toApiError(response: Response): Promise<CoordinationApiError> {
  const retryAfter = Number(response.headers.get("Retry-After"));
  const retryAfterSecs = Number.isFinite(retryAfter) && retryAfter > 0 ? retryAfter : null;
  let code = `http_${response.status}`;
  try {
    const parsed = (await response.json()) as Partial<ErrorBody>;
    if (typeof parsed.error === "string") code = parsed.error;
  } catch {
    // non-JSON error body keeps the http_<status> code
  }
  return new CoordinationApiError(code, response.status, retryAfterSecs);
}

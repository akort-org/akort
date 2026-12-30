import { act, cleanup, render, screen } from "@testing-library/react";
import { createElement as h, Fragment, type ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CoordinationApiError, HttpCoordinationApi } from "./client";
import { checkCoordinationUrl, normalizeCoordinationUrl } from "./connection";
import { CoordinationProvider, useCoordination, type CoordinationContextValue } from "./context";
import { base64UrlDecode, importOperatorSeed, resolveNamespace, revocationCanonicalString } from "./signing";
import type { RevocationEnvelope } from "./types";
import { useResource } from "./useResource";

const SEED_HEX = "00".repeat(31) + "07";
// core/mesh/src/canon.rs: coord_namespace(&[1; 32]).
const VECTOR_PUB_HEX = "01".repeat(32);
const VECTOR_NS = "72cd6e8422c407fb6d098690f1130b7ded7ec2f7f5e1d30bd9d521f015363793";

function memoryStorage(): Storage {
  const items = new Map<string, string>();
  return {
    get length() {
      return items.size;
    },
    clear: () => items.clear(),
    getItem: (key) => items.get(key) ?? null,
    key: (index) => [...items.keys()][index] ?? null,
    removeItem: (key) => void items.delete(key),
    setItem: (key, value) => void items.set(key, String(value)),
  };
}

beforeEach(() => {
  vi.stubGlobal("localStorage", memoryStorage());
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("signing", () => {
  it("signs the contract canonical string with a verifiable Ed25519 signature", async () => {
    const signer = await importOperatorSeed(SEED_HEX);
    const envelope = await signer.signRevocation({
      namespace: VECTOR_NS,
      environment_id: "env-1",
      device_id: "dev-1",
      issued_at_ms: 1234,
    });
    const canonical = revocationCanonicalString(VECTOR_NS, "env-1", "dev-1", 1234, envelope.nonce_b64);
    expect(canonical).toBe(`akort-revocation-v2\n${VECTOR_NS}\nenv-1\ndev-1\n1234\n${envelope.nonce_b64}`);
    const publicKey = await crypto.subtle.importKey(
      "raw",
      base64UrlDecode(envelope.operator_pub_b64),
      { name: "Ed25519" },
      false,
      ["verify"],
    );
    const ok = await crypto.subtle.verify(
      { name: "Ed25519" },
      publicKey,
      base64UrlDecode(envelope.signature_b64),
      new TextEncoder().encode(canonical),
    );
    expect(ok).toBe(true);
    expect(Object.keys(envelope).sort()).toEqual(
      ["device_id", "environment_id", "issued_at_ms", "nonce_b64", "operator_pub_b64", "signature_b64"],
    );
  });

  it("rejects seeds that are not 32 bytes", async () => {
    await expect(importOperatorSeed("abcd")).rejects.toThrow();
    await expect(importOperatorSeed(`${"+/".repeat(21)}8=`)).resolves.toBeTruthy();
  });

  it("matches the core/mesh canon.rs vectors", async () => {
    await expect(resolveNamespace("env_pub", VECTOR_PUB_HEX)).resolves.toBe(VECTOR_NS);
    expect(revocationCanonicalString("ns", "env", "dev", 4, "n")).toBe("akort-revocation-v2\nns\nenv\ndev\n4\nn");
    const canonical = revocationCanonicalString(VECTOR_NS, "env-a", "dev-1", 1, "nn");
    expect(canonical).toBe(`akort-revocation-v2\n${VECTOR_NS}\nenv-a\ndev-1\n1\nnn`);
  });

  it("resolves a namespace only from the declared kind of value", async () => {
    const pubB64 = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";
    await expect(resolveNamespace("env_pub", ` ${pubB64} `)).resolves.toBe(VECTOR_NS);
    await expect(resolveNamespace("env_pub", `${pubB64}=`)).resolves.toBe(VECTOR_NS);
    await expect(resolveNamespace("namespace", ` ${VECTOR_NS.toUpperCase()} `)).resolves.toBe(VECTOR_NS);
    await expect(resolveNamespace("namespace", VECTOR_PUB_HEX)).resolves.toBe(VECTOR_PUB_HEX);
    for (const bad of ["", "zz", VECTOR_PUB_HEX.slice(2), `${pubB64}A`, "env-1"]) {
      await expect(resolveNamespace("env_pub", bad), bad).rejects.toThrow("environment public key must be exactly 32 bytes");
    }
    for (const bad of ["", pubB64, VECTOR_NS.slice(1), `${VECTOR_NS}0`]) {
      await expect(resolveNamespace("namespace", bad), bad).rejects.toThrow("namespace must be exactly 64 hex characters");
    }
  });
});

describe("coordination url validation", () => {
  it("accepts https and loopback http, normalizing the trailing slash", () => {
    expect(checkCoordinationUrl("")).toBeNull();
    expect(normalizeCoordinationUrl("")).toBeNull();
    expect(normalizeCoordinationUrl(" https://coord.example.com/ ")).toBe("https://coord.example.com");
    expect(normalizeCoordinationUrl("https://coord.example.com/base//")).toBe("https://coord.example.com/base");
    for (const ok of ["http://localhost:8080", "http://127.0.0.1:8080/", "http://[::1]:8080"]) {
      expect(checkCoordinationUrl(ok)).toBeNull();
    }
  });

  it("rejects non-https remotes, credentials, query and fragment", () => {
    for (const bad of [
      "nonsense",
      "ftp://coord.example.com",
      "ws://coord.example.com",
      "http://coord.example.com",
      "http://localhost.evil.com",
      "https://user:pass@coord.example.com",
      "https://user@coord.example.com",
      "https://coord.example.com/?token=x",
      "https://coord.example.com/?",
      "https://coord.example.com/#frag",
    ]) {
      expect(checkCoordinationUrl(bad), bad).not.toBeNull();
      expect(normalizeCoordinationUrl(bad), bad).toBeNull();
    }
  });
});

const ENVELOPE: RevocationEnvelope = {
  environment_id: "env-1",
  device_id: "dev-1",
  operator_pub_b64: "pub",
  issued_at_ms: 10,
  nonce_b64: "nonce",
  signature_b64: "sig",
};

describe("HttpCoordinationApi", () => {
  it("sends the bearer token on admin routes only and maps error bodies", async () => {
    const calls: { url: string; auth: string | undefined }[] = [];
    const fetchStub: typeof fetch = async (input, init) => {
      const headers = init?.headers as Record<string, string>;
      calls.push({ url: String(input), auth: headers.Authorization });
      if (String(input).includes("/v2/ns/")) return Response.json({ accepted: true }, { status: 202 });
      return Response.json({ error: "unauthorized" }, { status: 401 });
    };
    const api = new HttpCoordinationApi("https://coord.test/", "tok", { fetch: fetchStub });
    await expect(api.getOverview()).rejects.toMatchObject({ code: "unauthorized", status: 401 });
    await api.postRevocation(VECTOR_NS, ENVELOPE);
    expect(calls[0]).toEqual({ url: "https://coord.test/v1/admin/overview", auth: "Bearer tok" });
    expect(calls[1]).toEqual({ url: `https://coord.test/v2/ns/${VECTOR_NS}/revocations`, auth: undefined });
  });

  it("refuses admin calls without a token and exposes no rendezvous method", async () => {
    const api = new HttpCoordinationApi("https://coord.test", "");
    await expect(api.getEnvironments()).rejects.toBeInstanceOf(CoordinationApiError);
    expect(Object.getOwnPropertyNames(Object.getPrototypeOf(api)).some((name) => /rendezvous/i.test(name))).toBe(false);
  });

  it("refuses to build a client for a URL the validator rejects", () => {
    expect(() => new HttpCoordinationApi("http://coord.example.com", "t")).toThrow(TypeError);
    expect(() => new HttpCoordinationApi("https://u:p@coord.example.com", "t")).toThrow(TypeError);
  });

  it("posts exactly the six contract fields", async () => {
    let body = "";
    const api = new HttpCoordinationApi("https://coord.test", "", {
      fetch: async (_input, init) => {
        body = String(init?.body);
        return Response.json({ accepted: true }, { status: 202 });
      },
    });
    const withExtras = { ...ENVELOPE, admin_token: "leak", extra: 1 } as RevocationEnvelope;
    await expect(api.postRevocation(VECTOR_NS, withExtras)).resolves.toEqual({ accepted: true });
    expect(JSON.parse(body)).toEqual(ENVELOPE);
  });

  it("reports a revocation as accepted only on 202 with the contract body", async () => {
    const responses = [
      Response.json({ accepted: true }, { status: 200 }),
      Response.json({ accepted: "yes" }, { status: 202 }),
      new Response("", { status: 202 }),
    ];
    const api = new HttpCoordinationApi("https://coord.test", "", { fetch: async () => responses.shift()! });
    for (const status of [200, 202, 202]) {
      await expect(api.postRevocation(VECTOR_NS, ENVELOPE)).rejects.toMatchObject({ code: "invalid_response", status });
    }
  });

  it("never sends a malformed namespace", async () => {
    let sent = 0;
    const api = new HttpCoordinationApi("https://coord.test", "", {
      fetch: async () => {
        sent += 1;
        return Response.json({ accepted: true }, { status: 202 });
      },
    });
    for (const bad of ["", "ns", "../../v1", VECTOR_NS.toUpperCase()]) {
      await expect(api.postRevocation(bad, ENVELOPE)).rejects.toMatchObject({ code: "invalid_namespace" });
    }
    expect(sent).toBe(0);
  });

  it("rejects 2xx bodies that do not match the contract shape", async () => {
    const bodies: unknown[] = [
      { wake_policy: "typed" },
      { environments: [{ environment_id: "e", privacy_mode: "typed", push_registrations: 0, revocations: 0 }] },
      { wake_policy: "loud" },
    ];
    const api = new HttpCoordinationApi("https://coord.test", "t", {
      fetch: async () => Response.json(bodies.shift()),
    });
    const calls = [
      () => api.getOverview(),
      () => api.getEnvironments(),
      () => api.setWakePolicy("typed"),
    ];
    for (const call of calls) {
      await expect(call()).rejects.toMatchObject({ code: "invalid_response", status: 200 });
    }
    const notJson = new HttpCoordinationApi("https://coord.test", "t", { fetch: async () => new Response("<html>") });
    await expect(notJson.getOverview()).rejects.toMatchObject({ code: "invalid_response" });
  });
});

class ScriptedSocket {
  static instances: ScriptedSocket[] = [];
  onmessage: ((e: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  onclose: (() => void) | null = null;
  closed = false;
  constructor(readonly url: string) {
    ScriptedSocket.instances.push(this);
  }
  close() {
    this.closed = true;
  }
}

function probeApi() {
  ScriptedSocket.instances = [];
  const api = new HttpCoordinationApi("https://coord.test", "t", {
    webSocket: ScriptedSocket as unknown as typeof WebSocket,
    probeTimeoutMs: 60_000,
  });
  const socket = () => ScriptedSocket.instances.at(-1)!;
  return { api, socket };
}

describe("probeTunnel", () => {
  it("is reachable only on a challenge frame with a valid nonce", async () => {
    const { api, socket } = probeApi();
    const ok = api.probeTunnel();
    socket().onmessage?.({ data: JSON.stringify({ type: "challenge", nonce_b64: "AbC-_1==" }) });
    await expect(ok).resolves.toMatchObject({ reachable: true, error: null });
    expect(socket().url).toBe("wss://coord.test/v1/tunnel");
    expect(socket().closed).toBe(true);

    for (const frame of [{ type: "challenge" }, { type: "challenge", nonce_b64: 7 }, { type: "challenge", nonce_b64: "" }]) {
      const probe = api.probeTunnel();
      socket().onmessage?.({ data: JSON.stringify(frame) });
      await expect(probe).resolves.toEqual({ reachable: false, latency_ms: null, error: "unexpected_frame" });
    }
  });

  it("ignores events after it settles", async () => {
    const { api, socket } = probeApi();
    const probe = api.probeTunnel();
    const scripted = socket();
    const onmessage = scripted.onmessage;
    scripted.onclose?.();
    onmessage?.({ data: JSON.stringify({ type: "challenge", nonce_b64: "n" }) });
    await expect(probe).resolves.toEqual({ reachable: false, latency_ms: null, error: "closed_before_challenge" });
    expect(scripted.onmessage).toBeNull();
  });

  it("rejects and closes the socket when aborted", async () => {
    const { api, socket } = probeApi();
    const controller = new AbortController();
    const probe = api.probeTunnel(controller.signal);
    controller.abort();
    await expect(probe).rejects.toMatchObject({ name: "AbortError" });
    expect(socket().closed).toBe(true);
    await expect(api.probeTunnel(controller.signal)).rejects.toMatchObject({ name: "AbortError" });
  });
});

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

describe("CoordinationProvider", () => {
  function renderProvider(child: () => ReactNode = () => null, props: { initialUrl?: string } = { initialUrl: "" }) {
    let ctx!: CoordinationContextValue;
    function Capture() {
      ctx = useCoordination();
      return h(Fragment, null, child());
    }
    render(h(CoordinationProvider, { forceMock: false, ...props, children: h(Capture) }));
    return () => ctx;
  }

  it("commits url and token atomically and never carries a token to a new url", () => {
    const ctx = renderProvider();
    expect(ctx().connection).toMatchObject({ id: 0, mode: "mock", coordinationUrl: "", adminToken: "" });

    act(() => void expect(ctx().applyConnection("https://a.example.com/", "tok-a")).toBeNull());
    expect(ctx().connection).toMatchObject({ id: 1, mode: "live", coordinationUrl: "https://a.example.com", adminToken: "tok-a" });
    expect(localStorage.getItem("akort.coordination_url")).toBe("https://a.example.com");

    act(() => void ctx().applyConnection("https://b.example.com"));
    expect(ctx().connection).toMatchObject({ id: 2, coordinationUrl: "https://b.example.com", adminToken: "" });

    let error: string | null = null;
    act(() => {
      error = ctx().applyConnection("https://u:p@c.example.com", "tok-c");
    });
    expect(error).not.toBeNull();
    expect(ctx().connection).toMatchObject({ id: 2, coordinationUrl: "https://b.example.com" });
    expect(localStorage.getItem("akort.coordination_url")).toBe("https://b.example.com");
  });

  it("drops a stored url that no longer validates", () => {
    localStorage.setItem("akort.coordination_url", "http://coord.example.com");
    const ctx = renderProvider(undefined, {});
    expect(ctx().connection.mode).toBe("mock");
    expect(localStorage.getItem("akort.coordination_url")).toBeNull();
  });

  it("useResource resets on connection change and ignores the superseded response", async () => {
    const pending = new Map<string, ReturnType<typeof deferred<string>>>();
    function Loaded() {
      const { connection } = useCoordination();
      const resource = useResource(() => {
        const d = deferred<string>();
        pending.set(connection.coordinationUrl, d);
        return d.promise;
      });
      return h("output", { "data-testid": "r" }, `${resource.connectionId}:${resource.loading}:${resource.data ?? "-"}`);
    }
    const ctx = renderProvider(() => h(Loaded));
    const text = () => screen.getByTestId("r").textContent;

    act(() => void ctx().applyConnection("https://a.example.com", "a"));
    await act(async () => pending.get("https://a.example.com")!.resolve("from-a"));
    expect(text()).toBe("1:false:from-a");

    act(() => void ctx().applyConnection("https://b.example.com", "b"));
    expect(text()).toBe("2:true:-");
    await act(async () => pending.get("https://a.example.com")!.resolve("late-a"));
    expect(text()).toBe("2:true:-");
    await act(async () => pending.get("https://b.example.com")!.resolve("from-b"));
    expect(text()).toBe("2:false:from-b");
  });
});

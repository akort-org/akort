import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { webcrypto } from "node:crypto";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { CoordinationApiError, type CoordinationApi } from "../api/client";
import { CoordinationProvider } from "../api/context";
import { MockCoordinationApi } from "../api/mock";
import { base64UrlDecode, revocationCanonicalString } from "../api/signing";
import type { RevocationEnvelope } from "../api/types";
import { Environments } from "./Environments";
import { Overview } from "./Overview";
import { ContextCapture, deferred, installDialogPolyfill, memoryStorage, type ContextProbe } from "./test-support";

beforeAll(() => {
  if (globalThis.crypto?.subtle === undefined) vi.stubGlobal("crypto", webcrypto);
  installDialogPolyfill();
});

const { storage, fake: fakeStorage } = memoryStorage();

beforeEach(() => {
  storage.clear();
  vi.stubGlobal("localStorage", fakeStorage);
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const SEED_HEX = "00".repeat(31) + "09";
// core/mesh/src/canon.rs: coord_namespace(&[1; 32]).
const ENV_PUB_HEX = "01".repeat(32);
const ENV_NS = "72cd6e8422c407fb6d098690f1130b7ded7ec2f7f5e1d30bd9d521f015363793";
// The mock's own probeTunnel ignores the signal; spying through the interface type keeps the signal visible.
const mockApiProto: CoordinationApi = MockCoordinationApi.prototype;
const SIGN_BUTTON = "Sign and relay revocation";

function renderMock(ui: React.ReactNode) {
  const probe = {} as ContextProbe;
  const view = render(
    <CoordinationProvider forceMock>
      <ContextCapture probe={probe} />
      {ui}
    </CoordinationProvider>,
  );
  return { ...view, switchConnection: () => act(() => void probe.current.applyConnection("https://other.test", "tok")) };
}

describe("Overview", () => {
  it("renders the zero-knowledge posture with both lists", async () => {
    renderMock(<Overview />);
    expect(screen.getByRole("heading", { name: "Zero-Knowledge E2EE posture" })).toBeTruthy();
    const can = screen.getByRole("heading", { name: "Server can see" }).parentElement as HTMLElement;
    const cannot = screen.getByRole("heading", { name: "Server cannot see" }).parentElement as HTMLElement;
    expect(within(can).getAllByRole("listitem").length).toBeGreaterThan(0);
    expect(within(can).getByText(/Ciphertext sizes/)).toBeTruthy();
    for (const item of ["Code", "Prompts", "Titles", "Repository names", "Pairing secrets", "Device signing keys", "Credentials"]) {
      expect(within(cannot).getByText(item)).toBeTruthy();
    }
    await screen.findByText("0.1.0-mock");
  });

  it("says the server sees the submitted wake_kind and generic policy only genericizes outgoing pushes", async () => {
    vi.spyOn(MockCoordinationApi.prototype, "getOverview").mockResolvedValue({
      version: "v",
      uptime_secs: 1,
      zero_knowledge: true,
      wake_policy: "generic",
      counters: {
        rendezvous_created: 0,
        rendezvous_consumed: 0,
        rendezvous_pending: 0,
        lockouts: 0,
        tunnel_frames: 0,
        tunnel_bytes: 0,
        wakeups: 0,
        revocations: 0,
      },
      connected_nodes: 0,
    });
    renderMock(<Overview />);
    const panel = (await screen.findByRole("heading", { name: "Wake policy" })).parentElement as HTMLElement;
    expect(panel.textContent).toContain("Outgoing pushes are generic");
    expect(panel.textContent).toContain("still sees the wake_kind each sender submits");
    const can = screen.getByRole("heading", { name: "Server can see" }).parentElement as HTMLElement;
    expect(can.textContent).toContain("only a sender that submits generic hides it");
  });

  it("keeps the posture banner when loading the overview fails", async () => {
    vi.spyOn(MockCoordinationApi.prototype, "getOverview").mockRejectedValue(new CoordinationApiError("unauthorized", 401));
    renderMock(<Overview />);
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("unauthorized");
    expect(screen.getByRole("heading", { name: "Server can see" })).toBeTruthy();
    expect(screen.getByRole("heading", { name: "Server cannot see" })).toBeTruthy();
  });

  it("probes the tunnel only on click", async () => {
    const probe = vi.spyOn(mockApiProto, "probeTunnel");
    renderMock(<Overview />);
    await screen.findByText("0.1.0-mock");
    expect(probe).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Probe tunnel" }));
    await screen.findByText("reachable");
    expect(probe).toHaveBeenCalledTimes(1);
    expect(probe.mock.calls[0]![0]).toBeInstanceOf(AbortSignal);
  });

  it("aborts the probe and drops its result when the connection changes", async () => {
    const pending = deferred<{ reachable: boolean; latency_ms: number | null; error: string | null }>();
    let signal: AbortSignal | undefined;
    vi.spyOn(mockApiProto, "probeTunnel").mockImplementation((given) => {
      signal = given;
      return pending.promise;
    });
    const { switchConnection } = renderMock(<Overview />);
    await screen.findByText("0.1.0-mock");
    fireEvent.click(screen.getByRole("button", { name: "Probe tunnel" }));
    expect(screen.getByRole("button", { name: "Probing…" })).toBeTruthy();

    switchConnection();
    expect(signal?.aborted).toBe(true);
    expect(screen.getByRole("button", { name: "Probe tunnel" })).toBeTruthy();

    await act(async () => {
      pending.resolve({ reachable: true, latency_ms: 1, error: null });
      await pending.promise;
    });
    expect(screen.queryByText("reachable")).toBeNull();
  });

  it("aborts the probe on unmount", async () => {
    let signal: AbortSignal | undefined;
    vi.spyOn(mockApiProto, "probeTunnel").mockImplementation((given) => {
      signal = given;
      return new Promise(() => {});
    });
    const { unmount } = renderMock(<Overview />);
    await screen.findByText("0.1.0-mock");
    fireEvent.click(screen.getByRole("button", { name: "Probe tunnel" }));
    unmount();
    expect(signal?.aborted).toBe(true);
  });
});

describe("Environments", () => {
  it("shows relay and direct path badges", async () => {
    renderMock(<Environments />);
    await screen.findByText("env-workstation");
    const badgeTexts = Array.from(document.querySelectorAll("tbody .badge")).map((el) => el.textContent);
    expect(badgeTexts).toContain("relay");
    expect(badgeTexts).toContain("direct");
    const direct = Array.from(document.querySelectorAll("tbody .badge")).find((el) => el.textContent === "direct");
    const relay = Array.from(document.querySelectorAll("tbody .badge")).find((el) => el.textContent === "relay");
    expect(direct?.className).not.toBe(relay?.className);
  });
});

describe("RevokeDialog", () => {
  async function openDialog() {
    const harness = renderMock(<Environments />);
    await screen.findByText("env-workstation");
    const opener = screen.getAllByRole("button", { name: "Revoke device" })[0]!;
    opener.focus();
    fireEvent.click(opener);
    return { ...harness, opener, dialog: screen.getByRole("dialog") };
  }

  function fillAndSubmit(dialog: HTMLElement) {
    fireEvent.change(within(dialog).getByLabelText("Environment public key"), { target: { value: ENV_PUB_HEX } });
    fireEvent.change(within(dialog).getByLabelText("device_id"), { target: { value: "dev-1" } });
    fireEvent.change(within(dialog).getByLabelText("Operator seed"), { target: { value: SEED_HEX } });
    fireEvent.click(within(dialog).getByRole("button", { name: SIGN_BUTTON }));
  }

  // Holds the Ed25519 signature back so a test can act while the dialog is still signing.
  function gateSigning() {
    const gate = deferred<void>();
    const signed = deferred<void>();
    const realSign = crypto.subtle.sign.bind(crypto.subtle) as (...args: unknown[]) => Promise<ArrayBuffer>;
    vi.spyOn(crypto.subtle, "sign").mockImplementation((async (...args: unknown[]) => {
      await gate.promise;
      const out = await realSign(...args);
      signed.resolve();
      return out;
    }) as typeof crypto.subtle.sign);
    return {
      release: () =>
        act(async () => {
          gate.resolve();
          await signed.promise;
          await new Promise((resolve) => setTimeout(resolve, 0));
        }),
    };
  }

  it("is a native modal dialog that moves focus in", async () => {
    const { dialog } = await openDialog();
    expect(dialog.tagName).toBe("DIALOG");
    expect(dialog.hasAttribute("open")).toBe(true);
    expect(document.activeElement).toBe(within(dialog).getByLabelText("device_id"));
  });

  it("restores focus to the opener after Escape and after Cancel", async () => {
    const { dialog, opener } = await openDialog();
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(opener);

    fireEvent.click(opener);
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(opener);
    expect(dialog.isConnected).toBe(false);
  });

  it("closes on the native cancel event too", async () => {
    const { dialog, opener } = await openDialog();
    fireEvent(dialog, new Event("cancel", { cancelable: true }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(opener);
  });

  it("validates device_id and gates submit", async () => {
    const { dialog } = await openDialog();
    const device = within(dialog).getByLabelText("device_id");
    const seed = within(dialog).getByLabelText("Operator seed");
    const submit = within(dialog).getByRole("button", { name: SIGN_BUTTON }) as HTMLButtonElement;
    fireEvent.change(seed, { target: { value: SEED_HEX } });
    expect(submit.disabled).toBe(true);
    fireEvent.change(device, { target: { value: "bad id!" } });
    expect(device.getAttribute("aria-invalid")).toBe("true");
    expect(within(dialog).getByText(/letters, digits, underscore or hyphen/)).toBeTruthy();
    expect(submit.disabled).toBe(true);
    fireEvent.change(device, { target: { value: "dev_1-ok" } });
    expect(device.getAttribute("aria-invalid")).toBe("false");
    expect(submit.disabled).toBe(true);
    fireEvent.change(within(dialog).getByLabelText("Environment public key"), { target: { value: ENV_PUB_HEX } });
    expect(submit.disabled).toBe(false);
  });

  it("closes on Escape and clears the seed", async () => {
    const { dialog, opener } = await openDialog();
    fireEvent.change(within(dialog).getByLabelText("Operator seed"), { target: { value: SEED_HEX } });
    fireEvent.keyDown(dialog, { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.click(opener);
    const reopened = screen.getByRole("dialog");
    expect((within(reopened).getByLabelText("Operator seed") as HTMLInputElement).value).toBe("");
    expect((within(reopened).getByLabelText("device_id") as HTMLInputElement).value).toBe("");
  });

  it("posts a verifiable signed envelope and never persists the seed", async () => {
    const posted: RevocationEnvelope[] = [];
    const namespaces: string[] = [];
    const post = vi.spyOn(MockCoordinationApi.prototype, "postRevocation").mockImplementation(async (namespace, envelope) => {
      namespaces.push(namespace);
      posted.push(envelope);
      return { accepted: true };
    });
    const setItem = fakeStorage.setItem;
    setItem.mockClear();
    const { dialog } = await openDialog();
    const seedInput = within(dialog).getByLabelText("Operator seed") as HTMLInputElement;
    fireEvent.change(within(dialog).getByLabelText("device_id"), { target: { value: "dev-42" } });
    fireEvent.change(within(dialog).getByLabelText("Environment public key"), { target: { value: ENV_PUB_HEX } });
    fireEvent.change(seedInput, { target: { value: SEED_HEX } });
    fireEvent.click(within(dialog).getByRole("button", { name: SIGN_BUTTON }));
    await screen.findByText(/relayed/);
    expect(post).toHaveBeenCalledTimes(1);

    expect(namespaces).toEqual([ENV_NS]);
    const envelope = posted[0]!;
    expect(Object.keys(envelope).sort()).toEqual([
      "device_id",
      "environment_id",
      "issued_at_ms",
      "nonce_b64",
      "operator_pub_b64",
      "signature_b64",
    ]);
    expect(envelope.environment_id).toBe("env-workstation");
    expect(envelope.device_id).toBe("dev-42");
    const canonical = `akort-revocation-v2\n${ENV_NS}\n${envelope.environment_id}\n${envelope.device_id}\n${envelope.issued_at_ms}\n${envelope.nonce_b64}`;
    expect(canonical).toBe(
      revocationCanonicalString(ENV_NS, envelope.environment_id, envelope.device_id, envelope.issued_at_ms, envelope.nonce_b64),
    );
    const publicKey = await crypto.subtle.importKey("raw", base64UrlDecode(envelope.operator_pub_b64), { name: "Ed25519" }, false, [
      "verify",
    ]);
    const ok = await crypto.subtle.verify(
      { name: "Ed25519" },
      publicKey,
      base64UrlDecode(envelope.signature_b64),
      new TextEncoder().encode(canonical),
    );
    expect(ok).toBe(true);

    expect(seedInput.value).toBe("");
    expect(JSON.stringify(envelope)).not.toContain(SEED_HEX);
    for (const call of setItem.mock.calls) expect(call.join(" ")).not.toContain(SEED_HEX);
    for (const [key, value] of storage) expect(`${key}=${value}`).not.toContain(SEED_HEX);
    await waitFor(() => expect(screen.getByRole("button", { name: "Close" })).toBeTruthy());
  });

  it("surfaces a server rejection with Retry-After", async () => {
    vi.spyOn(MockCoordinationApi.prototype, "postRevocation").mockRejectedValue(new CoordinationApiError("rate_limited", 429, 7));
    const { dialog } = await openDialog();
    fillAndSubmit(dialog);
    const alert = await within(dialog).findByRole("alert");
    expect(alert.textContent).toContain("Retry after 7s");
    expect(alert.textContent).toContain("rate_limited");
  });

  it("posts to a typed namespace unchanged and clears the value when its kind changes", async () => {
    const post = vi.spyOn(MockCoordinationApi.prototype, "postRevocation");
    const { dialog } = await openDialog();
    fireEvent.change(within(dialog).getByLabelText("Environment public key"), { target: { value: ENV_PUB_HEX } });
    fireEvent.change(within(dialog).getByLabelText("Identify the environment by"), { target: { value: "namespace" } });
    const namespace = within(dialog).getByLabelText("Namespace") as HTMLInputElement;
    expect(namespace.value).toBe("");
    fireEvent.change(namespace, { target: { value: ENV_NS } });
    fireEvent.change(within(dialog).getByLabelText("device_id"), { target: { value: "dev-1" } });
    fireEvent.change(within(dialog).getByLabelText("Operator seed"), { target: { value: SEED_HEX } });
    fireEvent.click(within(dialog).getByRole("button", { name: SIGN_BUTTON }));
    await within(dialog).findByRole("status");
    expect(post.mock.calls[0]![0]).toBe(ENV_NS);
  });

  it("refuses a malformed environment key without posting", async () => {
    const post = vi.spyOn(MockCoordinationApi.prototype, "postRevocation");
    const { dialog } = await openDialog();
    fireEvent.change(within(dialog).getByLabelText("device_id"), { target: { value: "dev-1" } });
    fireEvent.change(within(dialog).getByLabelText("Environment public key"), { target: { value: "env-workstation" } });
    fireEvent.change(within(dialog).getByLabelText("Operator seed"), { target: { value: SEED_HEX } });
    fireEvent.click(within(dialog).getByRole("button", { name: SIGN_BUTTON }));
    const alert = await within(dialog).findByRole("alert");
    expect(alert.textContent).toContain("environment public key must be exactly 32 bytes");
    expect(post).not.toHaveBeenCalled();
  });

  it.each([
    ["signer_not_enrolled", 403, "the device keeps its access"],
    ["namespace_quota", 429, "maximum number of namespaces"],
    ["replay", 409, "nonce was already used"],
    ["bad_signature", 400, "could not verify the signature"],
    ["capacity", 503, "out of space"],
    ["network_error", 0, "not confirmed"],
    ["invalid_response", 200, "Treat the device as not revoked"],
  ])("explains %s and never shows success", async (code, status, text) => {
    vi.spyOn(MockCoordinationApi.prototype, "postRevocation").mockRejectedValue(new CoordinationApiError(code, status));
    const { dialog } = await openDialog();
    fillAndSubmit(dialog);
    const alert = await within(dialog).findByRole("alert");
    expect(alert.textContent).toContain(text);
    expect(alert.textContent).toContain(`(${code})`);
    expect(within(dialog).queryByRole("status")).toBeNull();
  });

  it("Cancel while signing invalidates the pending post", async () => {
    const post = vi.spyOn(MockCoordinationApi.prototype, "postRevocation");
    const signing = gateSigning();
    const { dialog } = await openDialog();
    fillAndSubmit(dialog);
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    await signing.release();
    expect(post).not.toHaveBeenCalled();
  });

  it("Escape while signing invalidates the pending post", async () => {
    const post = vi.spyOn(MockCoordinationApi.prototype, "postRevocation");
    const signing = gateSigning();
    const { dialog } = await openDialog();
    fillAndSubmit(dialog);
    fireEvent.keyDown(dialog, { key: "Escape" });
    await signing.release();
    expect(post).not.toHaveBeenCalled();
  });

  it("unmounting while signing invalidates the pending post", async () => {
    const post = vi.spyOn(MockCoordinationApi.prototype, "postRevocation");
    const signing = gateSigning();
    const { dialog, unmount } = await openDialog();
    fillAndSubmit(dialog);
    unmount();
    await signing.release();
    expect(post).not.toHaveBeenCalled();
  });

  it("closes the dialog and refuses to post when the connection changes", async () => {
    const post = vi.spyOn(MockCoordinationApi.prototype, "postRevocation");
    const signing = gateSigning();
    const { dialog, switchConnection } = await openDialog();
    fillAndSubmit(dialog);
    switchConnection();
    expect(screen.queryByRole("dialog")).toBeNull();
    await signing.release();
    expect(post).not.toHaveBeenCalled();
  });

  it("does not carry dialog state to the new connection", async () => {
    const { dialog, switchConnection, opener } = await openDialog();
    fireEvent.change(within(dialog).getByLabelText("Operator seed"), { target: { value: SEED_HEX } });
    switchConnection();
    expect(screen.queryByRole("dialog")).toBeNull();
    await screen.findByText("env-workstation");
    fireEvent.click(screen.getAllByRole("button", { name: "Revoke device" })[0]!);
    expect((within(screen.getByRole("dialog")).getByLabelText("Operator seed") as HTMLInputElement).value).toBe("");
    expect(opener).toBeTruthy();
  });

  it("labels the dismiss button honestly once the request is in flight", async () => {
    const response = deferred<{ accepted: true }>();
    const post = vi.spyOn(MockCoordinationApi.prototype, "postRevocation").mockReturnValue(response.promise);
    const envs = vi.spyOn(MockCoordinationApi.prototype, "getEnvironments");
    const { dialog } = await openDialog();
    fillAndSubmit(dialog);
    const dismiss = await within(dialog).findByRole("button", { name: "Close (request already sent)" });
    expect(post).toHaveBeenCalledTimes(1);
    expect(within(dialog).queryByRole("button", { name: "Cancel" })).toBeNull();

    const loadsBefore = envs.mock.calls.length;
    fireEvent.click(dismiss);
    expect(screen.queryByRole("dialog")).toBeNull();
    await act(async () => {
      response.resolve({ accepted: true });
      await response.promise;
    });
    await waitFor(() => expect(envs.mock.calls.length).toBe(loadsBefore + 1));
  });

  it("does not reload the new connection when an in-flight post finishes after a switch", async () => {
    const response = deferred<{ accepted: true }>();
    vi.spyOn(MockCoordinationApi.prototype, "postRevocation").mockReturnValue(response.promise);
    const envs = vi.spyOn(MockCoordinationApi.prototype, "getEnvironments");
    const { dialog, switchConnection } = await openDialog();
    fillAndSubmit(dialog);
    await within(dialog).findByRole("button", { name: "Close (request already sent)" });
    switchConnection();
    await screen.findByText("env-workstation");
    const loadsAfterSwitch = envs.mock.calls.length;
    await act(async () => {
      response.resolve({ accepted: true });
      await response.promise;
    });
    expect(envs.mock.calls.length).toBe(loadsAfterSwitch);
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});

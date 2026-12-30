import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { checkCoordinationUrl } from "../api/connection";
import { CoordinationProvider } from "../api/context";
import { MockCoordinationApi } from "../api/mock";
import { Pairing, parsePairingInput } from "./Pairing";
import { SelfHost } from "./SelfHost";
import { ContextCapture, deferred, memoryStorage, type ContextProbe } from "./test-support";
import { WakePrivacy } from "./WakePrivacy";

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

const HANDLE = "AbCdEfGhIjKlMnOpQrStUv";

describe("parsePairingInput", () => {
  it("accepts a raw handle", () => {
    expect(parsePairingInput(`  ${HANDLE} `)).toEqual({ kind: "ok", handle: HANDLE });
  });

  it("rejects anything that is not a handle", () => {
    expect(parsePairingInput("short").kind).toBe("error");
    expect(parsePairingInput(`akort-pair:https://coord.example.com#${HANDLE}`).kind).toBe("error");
    expect(parsePairingInput(`${HANDLE}!`).kind).toBe("error");
    expect(parsePairingInput("a".repeat(65)).kind).toBe("error");
    expect(parsePairingInput("").kind).toBe("empty");
  });
});

describe("checkCoordinationUrl", () => {
  it("requires https except for localhost", () => {
    expect(checkCoordinationUrl("")).toBeNull();
    expect(checkCoordinationUrl("https://coord.example.com")).toBeNull();
    expect(checkCoordinationUrl("http://localhost:8080")).toBeNull();
    expect(checkCoordinationUrl("http://127.0.0.1:8080")).toBeNull();
    expect(checkCoordinationUrl("http://coord.example.com")).not.toBeNull();
    expect(checkCoordinationUrl("ftp://coord.example.com")).not.toBeNull();
    expect(checkCoordinationUrl("nonsense")).not.toBeNull();
  });
});

describe("Pairing", () => {
  function renderPairing(initialUrl: string) {
    return render(
      <CoordinationProvider forceMock={false} initialUrl={initialUrl}>
        <Pairing />
      </CoordinationProvider>,
    );
  }

  it("shows only the handle and coordination_url, with no invented link or QR format", () => {
    renderPairing("https://coord.example.com");
    fireEvent.change(screen.getByRole("textbox"), { target: { value: HANDLE } });
    const details = screen.getByRole("heading", { name: "Offer details" }).parentElement as HTMLElement;
    expect(within(details).getByText(HANDLE)).toBeTruthy();
    expect(within(details).getByText("https://coord.example.com")).toBeTruthy();
    expect(document.body.textContent).not.toContain("akort://");
    expect(document.body.textContent).not.toContain("akort-pair:");
    expect(document.body.textContent).not.toMatch(/deep link/i);
    expect(document.body.textContent).not.toMatch(/scan the QR|QR payload/i);
    expect(details.textContent).toContain("will come with the daemon and joiner integration");
  });

  it("says the coordination_url is not set when none is configured", () => {
    renderPairing("");
    fireEvent.change(screen.getByRole("textbox"), { target: { value: HANDLE } });
    expect(screen.getByText(/Not set/)).toBeTruthy();
  });

  it("reports an invalid handle without showing details", () => {
    renderPairing("");
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "short" } });
    expect(screen.getByText(/Not a handle/)).toBeTruthy();
    expect(screen.queryByRole("heading", { name: "Offer details" })).toBeNull();
  });
});

describe("WakePrivacy", () => {
  function renderWake() {
    const probe = {} as ContextProbe;
    const view = render(
      <CoordinationProvider forceMock>
        <ContextCapture probe={probe} />
        <WakePrivacy />
      </CoordinationProvider>,
    );
    return { ...view, switchConnection: () => act(() => void probe.current.applyConnection("https://other.test", "tok")) };
  }

  it("applies the selected policy", async () => {
    renderWake();
    const generic = await screen.findByRole("radio", { name: /Generic/ });
    fireEvent.click(generic);
    fireEvent.click(screen.getByRole("button", { name: "Apply policy" }));
    await waitFor(() => expect(screen.getByRole("status").textContent).toContain("generic"));
  });

  it("separates what APNs/FCM see from what this server sees", async () => {
    renderWake();
    await screen.findByRole("radio", { name: /Generic/ });
    const apns = screen.getByRole("row", { name: /seen by APNs\/FCM/ });
    expect(within(apns).getAllByRole("cell")[0]!.textContent).toBe("Exposed");
    expect(within(apns).getAllByRole("cell")[1]!.textContent).toBe("Hidden");
    const server = screen.getByRole("row", { name: /seen by this server/ });
    expect(within(server).getAllByRole("cell")[0]!.textContent).toBe("Sender decides");
    expect(within(server).getAllByRole("cell")[1]!.textContent).toBe("Sender decides");
    expect(server.textContent).toContain("origin daemon to submit generic");
  });

  it("drops a policy completion that lands after the connection changed", async () => {
    const response = deferred<{ wake_policy: "generic" }>();
    vi.spyOn(MockCoordinationApi.prototype, "setWakePolicy").mockReturnValue(response.promise);
    const { switchConnection } = renderWake();
    fireEvent.click(await screen.findByRole("radio", { name: /Generic/ }));
    fireEvent.click(screen.getByRole("button", { name: "Apply policy" }));
    switchConnection();
    await screen.findByRole("radio", { name: /Typed/ });
    await act(async () => {
      response.resolve({ wake_policy: "generic" });
      await response.promise;
    });
    expect(screen.queryByText(/Policy is now/)).toBeNull();
    expect((screen.getByRole("radio", { name: /Typed/ }) as HTMLInputElement).checked).toBe(true);
    expect((screen.getByRole("button", { name: "Apply policy" }) as HTMLButtonElement).disabled).toBe(true);
  });
});

describe("SelfHost", () => {
  function renderSelfHost() {
    return render(
      <CoordinationProvider forceMock={false} initialUrl="">
        <SelfHost />
      </CoordinationProvider>,
    );
  }

  it("applies the connection only on Apply and rejects an invalid url", () => {
    renderSelfHost();
    const input = screen.getByPlaceholderText("https://coord.example.com") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "http://coord.example.com" } });
    expect(screen.getByText(/https is required/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Apply" }));
    expect(screen.getByRole("alert").textContent).toContain("https is required");
    expect(screen.getByText("mock data")).toBeTruthy();

    fireEvent.change(input, { target: { value: "https://coord.example.com" } });
    expect(screen.getByText("mock data")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Apply" }));
    expect(screen.getByText("live")).toBeTruthy();
    expect(storage.get("akort.coordination_url")).toBe("https://coord.example.com");
  });

  it("resets the draft when the connection is applied", () => {
    renderSelfHost();
    fireEvent.change(screen.getByPlaceholderText("https://coord.example.com"), { target: { value: "https://coord.example.com" } });
    fireEvent.change(screen.getByLabelText(/Admin token/), { target: { value: "secret-token" } });
    fireEvent.click(screen.getByRole("button", { name: "Apply" }));
    expect((screen.getByLabelText(/Admin token/) as HTMLInputElement).value).toBe("");
    expect(JSON.stringify([...storage])).not.toContain("secret-token");
  });

  it("builds the image explicitly and never shows a placeholder registry", () => {
    renderSelfHost();
    const docker = document.querySelector("pre")!.textContent!;
    expect(docker).toContain("IMAGE=akort-coordination-server:local");
    expect(docker).toContain('docker build -t "$IMAGE" apps/coordination-server');
    expect(docker).toContain('"$IMAGE"');
    expect(docker).not.toContain("<you>");
    expect(docker).not.toContain("ghcr.io");
  });

  it("ships a conservative Kubernetes example", () => {
    renderSelfHost();
    fireEvent.click(screen.getByRole("tab", { name: "Kubernetes" }));
    const yaml = Array.from(document.querySelectorAll("pre")).map((el) => el.textContent).join("\n");
    expect(yaml).toMatch(/COORD_TRUST_PROXY\n\s+value: "0"/);
    expect(yaml).toContain("only behind an ingress that overwrites X-Forwarded-For");
    expect(yaml).toMatch(/requests:\n\s+memory: 256Mi/);
    expect(yaml).toMatch(/limits:\n\s+memory: 512Mi/);
    expect(yaml).toContain("replicas: 1");
    expect(yaml).not.toContain("<you>");
    expect(document.body.textContent).toContain("/v2/ns/{ns}/revocations");
    expect(document.body.textContent).not.toContain("/v1/revocations");
  });
});

// SPDX-License-Identifier: AGPL-3.0-only
import { AKORT_TAB_GROUP_COLOR_HEX, type BindingIdentity } from "./protocol";

export type StopBannerState = "idle" | "active" | "stopped";

export interface StopBannerOptions {
  shadowMode?: "closed" | "open";
  document?: Document;
}

const BANNER_ATTRIBUTE = "data-akort-banner";

// `all` comes first so the longhands after it win over the reset.
const HOST_STYLE: ReadonlyArray<readonly [string, string]> = [
  ["all", "initial"],
  ["display", "block"],
  ["position", "fixed"],
  ["top", "0"],
  ["left", "0"],
  ["right", "0"],
  ["width", "100%"],
  ["z-index", "2147483647"],
  ["visibility", "visible"],
  ["opacity", "1"],
  ["pointer-events", "auto"],
  ["transform", "none"],
  ["clip", "auto"],
  ["clip-path", "none"],
];

const GUARDED_HOST_ATTRIBUTES = ["style", "class", "hidden", "inert", "aria-hidden"];

function hardenHost(host: HTMLElement): void {
  for (const name of GUARDED_HOST_ATTRIBUTES) host.removeAttribute(name);
  for (const [name, value] of HOST_STYLE) host.style.setProperty(name, value, "important");
}

const BANNER_STYLES = `
:host {
  all: initial;
  display: block;
}
.akort-banner {
  box-sizing: border-box;
  position: fixed;
  top: 0;
  left: 0;
  right: 0;
  z-index: 2147483647;
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 8px 14px;
  background: #14110c;
  color: #ffffff;
  border-bottom: 3px solid ${AKORT_TAB_GROUP_COLOR_HEX};
  box-shadow: 0 2px 10px rgba(0, 0, 0, 0.35);
  font-family: system-ui, -apple-system, "Segoe UI", sans-serif;
  font-size: 14px;
  line-height: 1.3;
  pointer-events: auto;
}
.akort-badge {
  flex: none;
  padding: 3px 8px;
  border-radius: 4px;
  background: ${AKORT_TAB_GROUP_COLOR_HEX};
  color: #14110c;
  font-weight: 700;
  letter-spacing: 0.02em;
}
.akort-summary {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: #f4efe4;
}
.akort-stop {
  flex: none;
  padding: 6px 18px;
  border: 2px solid ${AKORT_TAB_GROUP_COLOR_HEX};
  border-radius: 5px;
  background: ${AKORT_TAB_GROUP_COLOR_HEX};
  color: #14110c;
  font: inherit;
  font-weight: 700;
  cursor: pointer;
}
.akort-stop:hover:not(:disabled) {
  filter: brightness(1.08);
}
.akort-stop:focus-visible {
  outline: 3px solid #ffffff;
  outline-offset: 2px;
}
.akort-stop:disabled {
  cursor: default;
  opacity: 0.75;
}
`;

export class StopBannerController {
  readonly #document: Document;
  readonly #shadowMode: "closed" | "open";
  #host: HTMLElement | null = null;
  #actorNode: HTMLElement | null = null;
  #missionNode: HTMLElement | null = null;
  #stopButton: HTMLButtonElement | null = null;
  #observer: MutationObserver | null = null;
  #observedRoot: Element | null = null;
  #documentObserver: MutationObserver | null = null;
  #hostObserver: MutationObserver | null = null;
  #state: StopBannerState = "idle";
  #binding: BindingIdentity | null = null;
  #onStop: ((binding: BindingIdentity) => void) | null = null;

  constructor(options: StopBannerOptions = {}) {
    this.#document = options.document ?? document;
    this.#shadowMode = options.shadowMode ?? "closed";
  }

  mount(binding: BindingIdentity, onStop: (binding: BindingIdentity) => void): void {
    if (this.#host !== null) this.unmount();
    this.#binding = binding;
    this.#onStop = onStop;
    this.#state = "active";

    const host = this.#document.createElement("div");
    host.setAttribute(BANNER_ATTRIBUTE, "active");
    hardenHost(host);

    const shadow = host.attachShadow({ mode: this.#shadowMode });
    const style = this.#document.createElement("style");
    style.textContent = BANNER_STYLES;

    const banner = this.#document.createElement("div");
    banner.className = "akort-banner";
    banner.setAttribute("role", "region");
    banner.setAttribute("aria-label", "Akort agent control");

    const badge = this.#document.createElement("span");
    badge.className = "akort-badge";
    badge.textContent = "Akort";

    const summary = this.#document.createElement("div");
    summary.className = "akort-summary";
    const actorNode = this.#document.createElement("span");
    actorNode.className = "akort-actor";
    const separator = this.#document.createElement("span");
    separator.textContent = " · ";
    const missionNode = this.#document.createElement("span");
    missionNode.className = "akort-mission";
    summary.appendChild(actorNode);
    summary.appendChild(separator);
    summary.appendChild(missionNode);

    const stopButton = this.#document.createElement("button");
    stopButton.type = "button";
    stopButton.className = "akort-stop";
    stopButton.textContent = "Stop";
    stopButton.setAttribute("data-akort-stop", "true");
    stopButton.setAttribute("aria-label", "Stop Akort agent access");
    stopButton.addEventListener("click", () => this.#triggerStop());

    banner.appendChild(badge);
    banner.appendChild(summary);
    banner.appendChild(stopButton);
    shadow.appendChild(style);
    shadow.appendChild(banner);

    this.#host = host;
    this.#actorNode = actorNode;
    this.#missionNode = missionNode;
    this.#stopButton = stopButton;
    this.#renderBinding();

    const root = this.#document.documentElement;
    root.appendChild(host);

    if (typeof MutationObserver !== "undefined") {
      this.#observer = new MutationObserver(() => this.#restoreHost());
      this.#observer.observe(root, { childList: true });
      this.#observedRoot = root;
      // A hostile page can swap out documentElement itself, which the root observer cannot see.
      this.#documentObserver = new MutationObserver(() => this.#restoreHost());
      this.#documentObserver.observe(this.#document, { childList: true });
      const hostObserver = new MutationObserver(() => {
        if (this.#state === "idle" || this.#host !== host) return;
        hardenHost(host);
        // Drop the records our own restore just queued so the observer does not loop.
        hostObserver.takeRecords();
      });
      hostObserver.observe(host, { attributes: true, attributeFilter: GUARDED_HOST_ATTRIBUTES });
      this.#hostObserver = hostObserver;
    }
  }

  update(binding: BindingIdentity): void {
    this.#binding = binding;
    this.#renderBinding();
  }

  markStopped(): void {
    if (this.#state !== "active") return;
    this.#state = "stopped";
    this.#renderState();
  }

  unmount(): void {
    if (this.#observer !== null) {
      this.#observer.disconnect();
      this.#observer = null;
    }
    if (this.#documentObserver !== null) {
      this.#documentObserver.disconnect();
      this.#documentObserver = null;
    }
    if (this.#hostObserver !== null) {
      this.#hostObserver.disconnect();
      this.#hostObserver = null;
    }
    this.#observedRoot = null;
    if (this.#host !== null && this.#host.isConnected) this.#host.remove();
    this.#host = null;
    this.#actorNode = null;
    this.#missionNode = null;
    this.#stopButton = null;
    this.#binding = null;
    this.#onStop = null;
    this.#state = "idle";
  }

  isMounted(): boolean {
    return this.#host !== null && this.#host.isConnected && this.#state !== "idle";
  }

  #restoreHost(): void {
    const host = this.#host;
    if (this.#state === "idle" || host === null) return;
    const root = this.#document.documentElement;
    if (root === null) return;
    if (root !== this.#observedRoot && this.#observer !== null) {
      this.#observer.disconnect();
      this.#observer.observe(root, { childList: true });
      this.#observedRoot = root;
    }
    if (host.parentNode === root) return;
    root.appendChild(host);
    hardenHost(host);
  }

  getState(): StopBannerState {
    return this.#state;
  }

  #renderBinding(): void {
    const binding = this.#binding;
    if (binding === null) return;
    if (this.#actorNode !== null) this.#actorNode.textContent = `Actor: ${binding.actor_id}`;
    if (this.#missionNode !== null) this.#missionNode.textContent = `Mission: ${binding.mission_id}`;
  }

  #renderState(): void {
    if (this.#host !== null) this.#host.setAttribute(BANNER_ATTRIBUTE, this.#state === "stopped" ? "stopped" : "active");
    if (this.#stopButton !== null) this.#stopButton.disabled = this.#state === "stopped";
  }

  #triggerStop(): void {
    if (this.#state !== "active") return;
    const binding = this.#binding;
    const onStop = this.#onStop;
    if (binding === null || onStop === null) return;
    this.#state = "stopped";
    this.#renderState();
    onStop(binding);
  }
}

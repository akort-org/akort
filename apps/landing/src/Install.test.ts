import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";
import { selectFallbackTarget } from "./CopyChip";
import { Install, applyInstallTabKey } from "./Install";
import {
  DEFAULT_INSTALL_OS,
  INSTALL_TABS,
  detectInstallOs,
  formatInstallCommands,
  getInstallTab,
  getNextInstallTabIndex,
  type InstallOs,
} from "./content/install";

const renderInstall = (initialOs?: InstallOs) =>
  renderToStaticMarkup(createElement(Install, { initialOs }));

const stripTags = (html: string) => html.replace(/<[^>]+>/g, "");

const getTabpanelTags = (html: string) =>
  [...html.matchAll(/<div[^>]*role="tabpanel"[^>]*>/g)].map((m) => m[0]);

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("detectInstallOs", () => {
  it("falls back to linux when navigator info is missing", () => {
    expect(DEFAULT_INSTALL_OS).toBe("linux");
    expect(detectInstallOs(null)).toBe("linux");
    expect(detectInstallOs({})).toBe("linux");
    expect(detectInstallOs({ platform: "", userAgent: "" })).toBe("linux");
  });

  it("detects Windows from userAgentData, platform, or userAgent tokens", () => {
    expect(detectInstallOs({ userAgentData: { platform: "Windows" } })).toBe("windows");
    expect(detectInstallOs({ platform: "Win32" })).toBe("windows");
    expect(detectInstallOs({ platform: "Win64" })).toBe("windows");
    expect(detectInstallOs({ platform: "WinNT" })).toBe("windows");
    expect(detectInstallOs({ userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)" })).toBe("windows");
    expect(detectInstallOs({ userAgent: "Mozilla/5.0 (compatible; WOW64)" })).toBe("windows");
  });

  it("detects macOS from userAgentData, platform, or userAgent tokens including Darwin", () => {
    expect(detectInstallOs({ userAgentData: { platform: "macOS" } })).toBe("macos");
    expect(detectInstallOs({ platform: "MacIntel" })).toBe("macos");
    expect(detectInstallOs({ platform: "Darwin" })).toBe("macos");
    expect(detectInstallOs({ userAgent: "Darwin Kernel Version 24.0.0" })).toBe("macos");
    expect(detectInstallOs({ userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)" })).toBe("macos");
  });

  it("treats mobile UAs and platforms as linux fallback rather than desktop macOS", () => {
    expect(detectInstallOs({ userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)" })).toBe("linux");
    expect(detectInstallOs({ userAgent: "Mozilla/5.0 (iPad; CPU OS 17_5 like Mac OS X)" })).toBe("linux");
    expect(detectInstallOs({ platform: "iPad" })).toBe("linux");
    expect(detectInstallOs({ userAgent: "Mozilla/5.0 (iPod touch; CPU iPhone OS 15_0 like Mac OS X)" })).toBe("linux");
    expect(detectInstallOs({ userAgentData: { platform: "iOS" } })).toBe("linux");
    expect(detectInstallOs({ userAgentData: { platform: "Android" } })).toBe("linux");
    expect(detectInstallOs({ userAgent: "Mozilla/5.0 (Linux; Android 14; Pixel 8)" })).toBe("linux");
  });

  it("defaults other platforms to linux", () => {
    expect(detectInstallOs({ userAgentData: { platform: "Linux" } })).toBe("linux");
    expect(detectInstallOs({ platform: "Linux x86_64" })).toBe("linux");
    expect(detectInstallOs({ userAgent: "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0)" })).toBe("linux");
  });

  it("respects priority order userAgentData > platform > userAgent", () => {
    expect(
      detectInstallOs({
        userAgentData: { platform: "Windows" },
        platform: "MacIntel",
        userAgent: "Linux",
      }),
    ).toBe("windows");
    expect(
      detectInstallOs({
        userAgentData: { platform: "" },
        platform: "MacIntel",
        userAgent: "Windows NT",
      }),
    ).toBe("macos");
    expect(
      detectInstallOs({
        userAgentData: { platform: "Linux" },
        userAgent: "Macintosh",
      }),
    ).toBe("linux");
  });
});

describe("install tab keyboard navigation", () => {
  it("moves across tabs with ArrowLeft, ArrowRight, Home, and End with wrap-around", () => {
    expect(INSTALL_TABS.map((tab) => tab.id)).toEqual(["windows", "linux", "macos"]);
    expect(getNextInstallTabIndex(0, "ArrowRight")).toBe(1);
    expect(getNextInstallTabIndex(2, "ArrowRight")).toBe(0);
    expect(getNextInstallTabIndex(0, "ArrowLeft")).toBe(2);
    expect(getNextInstallTabIndex(2, "ArrowLeft")).toBe(1);
    expect(getNextInstallTabIndex(1, "Home")).toBe(0);
    expect(getNextInstallTabIndex(0, "End")).toBe(2);
    expect(getNextInstallTabIndex(1, "Enter")).toBeNull();
    expect(getNextInstallTabIndex(1, "Tab")).toBeNull();
  });

  it("updates selection, focus, and visible panel through applyInstallTabKey", () => {
    let selected: InstallOs = "linux";
    let focused: InstallOs | null = null;
    const preventDefault = vi.fn();

    const next = applyInstallTabKey(
      { key: "ArrowRight", preventDefault },
      1,
      (os) => {
        selected = os;
      },
      (os) => {
        focused = os;
      },
    );

    expect(preventDefault).toHaveBeenCalledTimes(1);
    expect(next).toBe("macos");
    expect(selected).toBe("macos");
    expect(focused).toBe("macos");

    const html = renderInstall(selected);
    expect(html).toMatch(/id="install-tab-macos"[^>]*aria-selected="true"/);
    expect(html).toMatch(/id="install-tab-linux"[^>]*aria-selected="false"/);
    const macPanel = getTabpanelTags(html).find((tag) => tag.includes('id="install-panel-macos"'));
    const linuxPanel = getTabpanelTags(html).find((tag) => tag.includes('id="install-panel-linux"'));
    expect(macPanel).not.toMatch(/\bhidden\b/);
    expect(linuxPanel).toMatch(/\bhidden\b/);

    preventDefault.mockClear();
    focused = null;
    expect(
      applyInstallTabKey(
        { key: "Enter", preventDefault },
        2,
        (os) => {
          selected = os;
        },
        (os) => {
          focused = os;
        },
      ),
    ).toBeNull();
    expect(preventDefault).not.toHaveBeenCalled();
    expect(selected).toBe("macos");
    expect(focused).toBeNull();
  });
});

describe("selectFallbackTarget", () => {
  it("skips null and hidden targets without touching selection", () => {
    const createRange = vi.fn();
    const getSelection = vi.fn();
    vi.stubGlobal("document", { createRange });
    vi.stubGlobal("window", { getSelection });

    expect(selectFallbackTarget(null)).toBe(false);
    expect(selectFallbackTarget(undefined)).toBe(false);

    const hiddenTarget = {
      closest: vi.fn((selector: string) => (selector === "[hidden]" ? ({} as Element) : null)),
    } as unknown as HTMLElement;
    expect(selectFallbackTarget(hiddenTarget)).toBe(false);
    expect(hiddenTarget.closest).toHaveBeenCalledWith("[hidden]");
    expect(createRange).not.toHaveBeenCalled();
    expect(getSelection).not.toHaveBeenCalled();
  });

  it("selects visible target contents", () => {
    const range = { selectNodeContents: vi.fn() };
    const selection = { removeAllRanges: vi.fn(), addRange: vi.fn() };
    vi.stubGlobal("document", { createRange: vi.fn(() => range) });
    vi.stubGlobal("window", { getSelection: vi.fn(() => selection) });

    const visibleTarget = {
      closest: vi.fn(() => null),
    } as unknown as HTMLElement;
    expect(selectFallbackTarget(visibleTarget)).toBe(true);
    expect(range.selectNodeContents).toHaveBeenCalledWith(visibleTarget);
    expect(selection.removeAllRanges).toHaveBeenCalledTimes(1);
    expect(selection.addRange).toHaveBeenCalledWith(range);
  });
});

describe("formatInstallCommands", () => {
  it("produces per-OS command payloads referencing 0.1.0", () => {
    const win = formatInstallCommands(getInstallTab("windows"));
    const linux = formatInstallCommands(getInstallTab("linux"));
    const macos = formatInstallCommands(getInstallTab("macos"));

    expect(win).toContain("0.1.0");
    expect(win).toContain("coming soon on GitHub Releases");
    expect(win).toContain("SignPath Foundation");
    expect(win).toContain("WSL2");
    expect(win).not.toContain("1.0.0");

    expect(linux).toContain("0.1.0");
    expect(linux).toContain("linux-x86_64 / linux-aarch64 (.tar.gz)");
    expect(linux).toContain("nix run github:akort-org/akort");
    expect(linux).toContain("./target/release/akortd");
    expect(linux).toContain("./target/release/akort-desktop");
    expect(linux).not.toContain("1.0.0");

    expect(macos).toContain("0.1.0");
    expect(macos).toContain("macos-arm64 / macos-x86_64 (.tar.gz)");
    expect(macos).toContain("nix run github:akort-org/akort");
    expect(macos).toContain("./target/release/akortd");
    expect(macos).toContain("./target/release/akort-desktop");
    expect(macos).not.toContain("1.0.0");

    expect(win).not.toBe(linux);
    expect(linux).not.toBe(macos);
  });
});

describe("Install section markup", () => {
  it("renders accessible tablist in exact order Windows (soon) | Linux | macOS defaulting to Linux", () => {
    const html = renderInstall();
    expect(html).toContain('id="install"');
    expect(html).toContain('role="tablist"');

    const tabs = [...html.matchAll(/<button[^>]*role="tab"[^>]*>.*?<\/button>/g)].map((m) => m[0]);
    expect(tabs).toHaveLength(3);
    expect(stripTags(tabs[0]!)).toBe("Windows (soon)");
    expect(stripTags(tabs[1]!)).toBe("Linux");
    expect(stripTags(tabs[2]!)).toBe("macOS");

    expect(tabs[0]).toContain('aria-selected="false"');
    expect(tabs[0]).toContain('tabindex="-1"');
    expect(tabs[1]).toContain('aria-selected="true"');
    expect(tabs[1]).toContain('tabindex="0"');
    expect(tabs[2]).toContain('aria-selected="false"');
    expect(tabs[2]).toContain('tabindex="-1"');

    const panelTags = getTabpanelTags(html);
    expect(panelTags).toHaveLength(3);
    for (const tab of tabs) {
      const match = tab.match(/aria-controls="([^"]+)"/);
      expect(match).not.toBeNull();
      expect(panelTags.some((tag) => tag.includes(`id="${match![1]}"`))).toBe(true);
    }

    expect(html).toContain('aria-label="Copy Linux install commands"');
  });

  it("keeps all 3 tabpanels mounted with hidden only on inactive panels and renders always-visible SignPath notice", () => {
    const expectations: Record<InstallOs, { snippet: string; copyLabel: string; panelId: string; tabId: string }> = {
      windows: {
        snippet: "Native Windows x86_64 installers/binaries for 0.1.0 are coming soon",
        copyLabel: "Copy Windows install commands",
        panelId: "install-panel-windows",
        tabId: "install-tab-windows",
      },
      linux: {
        snippet: "linux-x86_64 / linux-aarch64 (.tar.gz)",
        copyLabel: "Copy Linux install commands",
        panelId: "install-panel-linux",
        tabId: "install-tab-linux",
      },
      macos: {
        snippet: "macos-arm64 / macos-x86_64 (.tar.gz)",
        copyLabel: "Copy macOS install commands",
        panelId: "install-panel-macos",
        tabId: "install-tab-macos",
      },
    };

    for (const os of ["windows", "linux", "macos"] as const) {
      const html = renderInstall(os);
      const spec = expectations[os];
      const plainText = stripTags(html);
      const panelTags = getTabpanelTags(html);
      expect(panelTags).toHaveLength(3);

      for (const panelOs of ["windows", "linux", "macos"] as const) {
        const panelSpec = expectations[panelOs];
        const tag = panelTags.find((t) => t.includes(`id="${panelSpec.panelId}"`));
        expect(tag).toBeDefined();
        expect(tag).toContain(`aria-labelledby="${panelSpec.tabId}"`);
        if (panelOs === os) {
          expect(tag).not.toMatch(/\bhidden\b/);
        } else {
          expect(tag).toMatch(/\bhidden\b/);
        }
        expect(html).toContain(`aria-label="${panelSpec.copyLabel}"`);
        expect(html).toContain(panelSpec.snippet);
      }

      expect(html).not.toContain("1.0.0");

      const panelEnd = html.lastIndexOf("</ol>");
      const noteStart = html.indexOf('class="install-note"');
      const signingStart = html.indexOf('class="install-signing"');
      expect(noteStart).toBeGreaterThan(panelEnd);
      expect(signingStart).toBeGreaterThan(panelEnd);

      expect(html).toContain(
        '<a href="https://github.com/akort-org/akort/releases" class="install-inline-link" rel="noopener noreferrer">GitHub Releases</a>',
      );
      expect(plainText).toContain(
        "Free Windows code signing provided by SignPath.io, certificate by SignPath Foundation. See our Code Signing Policy.",
      );
      expect(html).toContain(
        'href="https://signpath.io/?utm_source=foundation&amp;utm_medium=github&amp;utm_campaign=akort"',
      );
      expect(html).toContain(
        'href="https://signpath.org/?utm_source=foundation&amp;utm_medium=github&amp;utm_campaign=akort"',
      );
      expect(html).toContain(
        'href="https://github.com/akort-org/akort#code-signing-policy"',
      );
      for (const label of ["SignPath.io", "SignPath Foundation", "Code Signing Policy"]) {
        expect(html).toContain(`rel="noopener noreferrer">${label}</a>`);
      }
      expect(spec.panelId).toBe(`install-panel-${os}`);
    }
  });
});

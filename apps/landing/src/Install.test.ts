import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";
import { selectFallbackTarget } from "./CopyChip";
import { Install, applyInstallTabKey, applyMethodTabKey } from "./Install";
import {
  DEFAULT_INSTALL_OS,
  INSTALL_TABS,
  detectInstallOs,
  formatInstallCommands,
  getInstallMethod,
  getInstallTab,
  getNextInstallTabIndex,
  type InstallMethodId,
  type InstallOs,
} from "./content/install";

const renderInstall = (initialOs?: InstallOs, initialMethod?: InstallMethodId) =>
  renderToStaticMarkup(createElement(Install, { initialOs, initialMethod }));

const stripTags = (html: string) => html.replace(/<[^>]+>/g, "");

const getOsTabpanelTags = (html: string) =>
  [...html.matchAll(/<div[^>]*id="install-panel-(?:windows|linux|macos)"[^>]*>/g)].map((m) => m[0]);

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
  it("moves across OS and package-manager tabs with wrap-around", () => {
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

  it("updates OS selection, focus, and visible panel through applyInstallTabKey", () => {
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
    const macPanel = getOsTabpanelTags(html).find((tag) => tag.includes('id="install-panel-macos"'));
    const linuxPanel = getOsTabpanelTags(html).find((tag) => tag.includes('id="install-panel-linux"'));
    expect(macPanel).not.toMatch(/\bhidden\b/);
    expect(linuxPanel).toMatch(/\bhidden\b/);
  });

  it("updates package-manager method selection through applyMethodTabKey", () => {
    const linux = getInstallTab("linux");
    let selected: InstallMethodId = "release";
    let focused: InstallMethodId | null = null;
    const preventDefault = vi.fn();

    const next = applyMethodTabKey(
      { key: "ArrowRight", preventDefault },
      linux.methods,
      0,
      (method) => {
        selected = method;
      },
      (method) => {
        focused = method;
      },
    );

    expect(preventDefault).toHaveBeenCalledTimes(1);
    expect(next).toBe("nix");
    expect(selected).toBe("nix");
    expect(focused).toBe("nix");

    const html = renderInstall("linux", "nix");
    expect(html).toContain('id="install-method-linux-nix"');
    expect(html).toContain("nix run github:akort-org/akort");
    expect(html).not.toContain("git clone");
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
  it("produces clean, runnable per-OS and per-method payloads without mixed comments", () => {
    const linux = getInstallTab("linux");
    const macos = getInstallTab("macos");
    const windows = getInstallTab("windows");

    const linuxRelease = formatInstallCommands(linux, "release");
    expect(linuxRelease).toContain("akort-0.1.0-linux-x86_64.tar.gz");
    expect(linuxRelease).toContain("./akort-0.1.0-linux-x86_64/akort-desktop");
    expect(linuxRelease).not.toContain("#");
    expect(linuxRelease).not.toContain("nix run");
    expect(linuxRelease).not.toContain("git clone");

    expect(formatInstallCommands(linux, "nix")).toBe("nix run github:akort-org/akort");
    expect(formatInstallCommands(linux, "cargo")).toContain("cargo build --release");
    expect(formatInstallCommands(linux, "cargo")).not.toContain("#");

    const macRelease = formatInstallCommands(macos, "release");
    expect(macRelease).toContain("akort-0.1.0-macos-arm64.tar.gz");
    expect(macRelease).toContain("./akort-0.1.0-macos-arm64/akort-desktop");
    expect(macRelease).not.toContain("nix run");

    expect(formatInstallCommands(windows, "installer")).toContain("0.1.0");
    expect(formatInstallCommands(windows, "installer")).toContain("SignPath Foundation");
    expect(formatInstallCommands(windows, "wsl2")).toContain("cargo build --release");
    expect(getInstallMethod(windows).id).toBe("installer");
  });
});

describe("Install section markup", () => {
  it("renders OS switcher Windows (soon) | Linux | macOS and package-manager tabs", () => {
    const html = renderInstall();
    expect(html).toContain('id="install"');

    const osTabs = [
      ...html.matchAll(/<button[^>]*id="install-tab-(?:windows|linux|macos)"[^>]*>.*?<\/button>/g),
    ].map((m) => m[0]);
    expect(osTabs).toHaveLength(3);
    expect(stripTags(osTabs[0]!)).toBe("Windows (soon)");
    expect(stripTags(osTabs[1]!)).toBe("Linux");
    expect(stripTags(osTabs[2]!)).toBe("macOS");

    expect(osTabs[0]).toContain('aria-selected="false"');
    expect(osTabs[1]).toContain('aria-selected="true"');
    expect(osTabs[2]).toContain('aria-selected="false"');

    const linuxMethodTabs = [
      ...html.matchAll(/<button[^>]*id="install-method-linux-[^"]+"[^>]*>.*?<\/button>/g),
    ].map((m) => stripTags(m[0]));
    expect(linuxMethodTabs).toEqual(["Release", "Nix", "Cargo"]);

    const windowsMethodTabs = [
      ...html.matchAll(/<button[^>]*id="install-method-windows-[^"]+"[^>]*>.*?<\/button>/g),
    ].map((m) => stripTags(m[0]));
    expect(windowsMethodTabs).toEqual(["Installer (soon)", "WSL2"]);

    expect(html).toContain('aria-label="Copy Linux release install commands"');
  });

  it("keeps all 3 OS panels mounted and renders always-visible SignPath notice", () => {
    for (const os of ["windows", "linux", "macos"] as const) {
      const html = renderInstall(os);
      const plainText = stripTags(html);
      const panelTags = getOsTabpanelTags(html);
      expect(panelTags).toHaveLength(3);

      for (const panelOs of ["windows", "linux", "macos"] as const) {
        const tag = panelTags.find((t) => t.includes(`id="install-panel-${panelOs}"`));
        expect(tag).toBeDefined();
        expect(tag).toContain(`aria-labelledby="install-tab-${panelOs}"`);
        if (panelOs === os) {
          expect(tag).not.toMatch(/\bhidden\b/);
        } else {
          expect(tag).toMatch(/\bhidden\b/);
        }
      }

      expect(html).not.toContain("1.0.0");
      expect(plainText).toContain(
        "Free Windows code signing provided by SignPath.io, certificate by SignPath Foundation. See our Code Signing Policy.",
      );
      expect(html).toContain(
        'href="https://signpath.io/?utm_source=foundation&amp;utm_medium=github&amp;utm_campaign=akort"',
      );
      expect(html).toContain(
        'href="https://signpath.org/?utm_source=foundation&amp;utm_medium=github&amp;utm_campaign=akort"',
      );
      expect(html).toContain('href="https://github.com/akort-org/akort#code-signing-policy"');
    }
  });
});

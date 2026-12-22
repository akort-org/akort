import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { ExternalIcon, GitHubIcon } from "./components/Icons";
import {
  DEFAULT_INSTALL_OS,
  INSTALL_COPY,
  detectInstallOs,
  formatInstallCommands,
  getInstallMethod,
  getInstallTab,
  getNextInstallTabIndex,
  type InstallMethodId,
  type InstallMethodSpec,
  type InstallOs,
  type InstallTabSpec,
} from "./content/install";
import { CopyChip } from "./CopyChip";

export interface InstallProps {
  initialOs?: InstallOs;
  initialMethod?: InstallMethodId;
}

export function applyInstallTabKey(
  event: Pick<KeyboardEvent, "key" | "preventDefault">,
  currentIndex: number,
  onSelect: (os: InstallOs) => void,
  onFocus: (os: InstallOs) => void,
): InstallOs | null {
  const nextIndex = getNextInstallTabIndex(currentIndex, event.key, INSTALL_COPY.tabs.length);
  if (nextIndex === null) return null;
  const nextTab = INSTALL_COPY.tabs[nextIndex];
  if (!nextTab) return null;
  event.preventDefault();
  onSelect(nextTab.id);
  onFocus(nextTab.id);
  return nextTab.id;
}

export function applyMethodTabKey(
  event: Pick<KeyboardEvent, "key" | "preventDefault">,
  methods: readonly InstallMethodSpec[],
  currentIndex: number,
  onSelect: (method: InstallMethodId) => void,
  onFocus: (method: InstallMethodId) => void,
): InstallMethodId | null {
  const nextIndex = getNextInstallTabIndex(currentIndex, event.key, methods.length);
  if (nextIndex === null) return null;
  const nextMethod = methods[nextIndex];
  if (!nextMethod) return null;
  event.preventDefault();
  onSelect(nextMethod.id);
  onFocus(nextMethod.id);
  return nextMethod.id;
}

function InstallPanel({
  tab,
  active,
  selectedMethodId,
  onSelectMethod,
}: {
  tab: InstallTabSpec;
  active: boolean;
  selectedMethodId: InstallMethodId;
  onSelectMethod: (method: InstallMethodId) => void;
}) {
  const listRef = useRef<HTMLOListElement | null>(null);
  const methodRefs = useRef<Partial<Record<InstallMethodId, HTMLButtonElement | null>>>({});
  const activeMethod = getInstallMethod(tab, selectedMethodId);

  function handleMethodKeyDown(event: KeyboardEvent<HTMLButtonElement>, currentIndex: number) {
    applyMethodTabKey(event, tab.methods, currentIndex, onSelectMethod, (id) =>
      methodRefs.current[id]?.focus(),
    );
  }

  return (
    <div
      id={`install-panel-${tab.id}`}
      role="tabpanel"
      aria-labelledby={`install-tab-${tab.id}`}
      hidden={!active}
      className="install-block"
    >
      <div className="install-block-head">
        <div
          className="install-methods"
          role="tablist"
          aria-label={`${tab.label} ${INSTALL_COPY.methodSwitcherLabel.toLowerCase()}`}
        >
          {tab.methods.map((method, index) => {
            const selected = method.id === activeMethod.id;
            return (
              <button
                key={method.id}
                ref={(el) => {
                  methodRefs.current[method.id] = el;
                }}
                id={`install-method-${tab.id}-${method.id}`}
                type="button"
                role="tab"
                aria-selected={selected}
                aria-controls={`install-method-panel-${tab.id}-${method.id}`}
                tabIndex={selected ? 0 : -1}
                className={
                  selected ? "install-method-tab install-method-tab--active mono" : "install-method-tab mono"
                }
                onClick={() => onSelectMethod(method.id)}
                onKeyDown={(event) => handleMethodKeyDown(event, index)}
              >
                <span>{method.label}</span>
                {method.badge ? (
                  <>
                    <span className="sr-only"> (</span>
                    <span className="install-tab-badge mono">{method.badge}</span>
                    <span className="sr-only">)</span>
                  </>
                ) : null}
              </button>
            );
          })}
        </div>

        {activeMethod.lines.length > 0 ? (
          <CopyChip
            text={formatInstallCommands(tab, activeMethod.id)}
            labels={{ ...INSTALL_COPY.copy, idleAriaLabel: activeMethod.copyAriaLabel }}
            selectRef={listRef}
          />
        ) : (
          <a
            href={INSTALL_COPY.releasesButton.href}
            className="copy-btn install-releases-btn"
            rel="noopener noreferrer"
            aria-label={INSTALL_COPY.releasesButton.ariaLabel}
          >
            <span>{INSTALL_COPY.releasesButton.label}</span>
            <ExternalIcon size={14} />
          </a>
        )}
      </div>

      <div
        id={`install-method-panel-${tab.id}-${activeMethod.id}`}
        role="tabpanel"
        aria-labelledby={`install-method-${tab.id}-${activeMethod.id}`}
      >
        {activeMethod.lines.length > 0 ? (
          <ol ref={listRef} className="install-commands" aria-label={activeMethod.commandsLabel}>
            {activeMethod.lines.map((line) => (
              <li key={line.id} className="install-command mono">
                <span className="install-prompt" aria-hidden="true">
                  $
                </span>
                <code>{line.command}</code>
              </li>
            ))}
          </ol>
        ) : activeMethod.notice ? (
          <div className="install-notice-body">
            <p className="install-notice-title">{activeMethod.notice.title}</p>
            <p className="install-notice-copy">{activeMethod.notice.body}</p>
          </div>
        ) : null}

        {activeMethod.footnote ? (
          <p className="install-footnote mono">{activeMethod.footnote}</p>
        ) : null}
      </div>
    </div>
  );
}

export function Install({ initialOs, initialMethod }: InstallProps) {
  const [activeOs, setActiveOs] = useState<InstallOs>(initialOs ?? DEFAULT_INSTALL_OS);
  const [methodsByOs, setMethodsByOs] = useState<Record<InstallOs, InstallMethodId>>(() => ({
    windows:
      initialOs === "windows" && initialMethod ? initialMethod : getInstallTab("windows").defaultMethod,
    linux: initialOs === "linux" && initialMethod ? initialMethod : getInstallTab("linux").defaultMethod,
    macos: initialOs === "macos" && initialMethod ? initialMethod : getInstallTab("macos").defaultMethod,
  }));
  const tabRefs = useRef<Partial<Record<InstallOs, HTMLButtonElement | null>>>({});

  // Defer OS auto-detection until after hydration so SSR and initial client render match.
  useEffect(() => {
    if (initialOs !== undefined) return;
    setActiveOs(detectInstallOs());
  }, [initialOs]);

  const activeTab = getInstallTab(activeOs);

  function handleTabKeyDown(event: KeyboardEvent<HTMLButtonElement>, currentIndex: number) {
    applyInstallTabKey(event, currentIndex, setActiveOs, (os) => tabRefs.current[os]?.focus());
  }

  function handleSelectMethod(os: InstallOs, method: InstallMethodId) {
    setMethodsByOs((prev) => ({ ...prev, [os]: method }));
  }

  return (
    <section id={INSTALL_COPY.id} className="install" aria-labelledby={INSTALL_COPY.headingId}>
      <div className="install-glow" aria-hidden="true" />
      <div className="install-inner">
        <h2 id={INSTALL_COPY.headingId} className="install-title">
          {INSTALL_COPY.heading}
          <span className="pin-square" aria-hidden="true" />
        </h2>

        <div className="install-switcher" role="tablist" aria-label={INSTALL_COPY.switcherLabel}>
          {INSTALL_COPY.tabs.map((tab, index) => {
            const selected = tab.id === activeTab.id;
            return (
              <button
                key={tab.id}
                ref={(el) => {
                  tabRefs.current[tab.id] = el;
                }}
                id={`install-tab-${tab.id}`}
                type="button"
                role="tab"
                aria-selected={selected}
                aria-controls={`install-panel-${tab.id}`}
                tabIndex={selected ? 0 : -1}
                className={selected ? "install-tab install-tab--active" : "install-tab"}
                onClick={() => setActiveOs(tab.id)}
                onKeyDown={(event) => handleTabKeyDown(event, index)}
              >
                <span>{tab.label}</span>
                {tab.badge ? (
                  <>
                    <span className="sr-only"> (</span>
                    <span className="install-tab-badge mono">{tab.badge}</span>
                    <span className="sr-only">)</span>
                  </>
                ) : null}
              </button>
            );
          })}
        </div>

        {INSTALL_COPY.tabs.map((tab) => (
          <InstallPanel
            key={tab.id}
            tab={tab}
            active={tab.id === activeTab.id}
            selectedMethodId={methodsByOs[tab.id]}
            onSelectMethod={(method) => handleSelectMethod(tab.id, method)}
          />
        ))}

        <p className="install-note">
          <span className="install-note-dot" aria-hidden="true" />
          <span>
            {INSTALL_COPY.note.prefix}
            <a
              href={INSTALL_COPY.note.href}
              className="install-inline-link"
              rel="noopener noreferrer"
            >
              {INSTALL_COPY.note.linkLabel}
            </a>
          </span>
        </p>
        <p className="install-signing">
          {INSTALL_COPY.signing.prefix}
          <a
            href={INSTALL_COPY.signing.provider.href}
            className="install-signing-link"
            rel="noopener noreferrer"
          >
            {INSTALL_COPY.signing.provider.label}
          </a>
          {INSTALL_COPY.signing.middle}
          <a
            href={INSTALL_COPY.signing.foundation.href}
            className="install-signing-link"
            rel="noopener noreferrer"
          >
            {INSTALL_COPY.signing.foundation.label}
          </a>
          {INSTALL_COPY.signing.policyPrefix}
          <a
            href={INSTALL_COPY.signing.policy.href}
            className="install-signing-link"
            rel="noopener noreferrer"
          >
            {INSTALL_COPY.signing.policy.label}
          </a>
          {INSTALL_COPY.signing.suffix}
        </p>
        <a
          href={INSTALL_COPY.github.href}
          className="install-link"
          rel="noopener noreferrer"
          aria-label={INSTALL_COPY.github.ariaLabel}
        >
          <GitHubIcon size={18} />
          <span>{INSTALL_COPY.github.label}</span>
          <ExternalIcon size={14} />
        </a>
      </div>
    </section>
  );
}

import { useRef } from "react";
import { DESIGN_INSTALL, type InstallRow } from "../content/design";
import { CopyChip } from "../CopyChip";
import { CodeLines } from "./Code";

const LIBRARY_SOURCE = DESIGN_INSTALL.library.map((line) => line.parts.join("")).join("\n");

function CommandRow({ name, command }: { name: string; command: string }) {
  const commandRef = useRef<HTMLElement | null>(null);
  return (
    <li className="design-row">
      <span className="design-row-name">{name}</span>
      <code ref={commandRef} className="design-row-command">
        {command}
      </code>
      <CopyChip
        text={command}
        labels={{ ...DESIGN_INSTALL.copy, idleAriaLabel: `Copy the ${name} command` }}
        selectRef={commandRef}
        className="copy-btn--quiet"
      />
    </li>
  );
}

function Row({ row }: { row: InstallRow }) {
  if (row.command !== undefined) return <CommandRow name={row.name} command={row.command} />;
  if (row.link === undefined) return null;
  return (
    <li className="design-row">
      <span className="design-row-name">{row.name}</span>
      <span className="design-row-command mono">{row.link.text}</span>
      <a
        href={row.link.href}
        className="copy-btn copy-btn--quiet"
        rel="noopener noreferrer"
        aria-label={`Open GitHub Releases for ${row.name}`}
      >
        {DESIGN_INSTALL.openLabel}
      </a>
    </li>
  );
}

export function InstallDesign() {
  const libraryRef = useRef<HTMLElement | null>(null);
  return (
    <section id="install" className="design-section design-install" aria-labelledby="design-install-heading">
      <div className="design-install-inner">
        <h2 id="design-install-heading" className="design-closing">
          {DESIGN_INSTALL.title}{" "}
          <span className="design-nowrap">
            {DESIGN_INSTALL.titleName}
            <span className="hero-pin" aria-hidden="true" />
          </span>
        </h2>
        <ul className="design-rows">
          {DESIGN_INSTALL.rows.map((row) => (
            <Row key={row.name} row={row} />
          ))}
        </ul>
        <div className="design-panel design-library">
          <pre className="design-code">
            <code ref={libraryRef}>
              <CodeLines lines={DESIGN_INSTALL.library} />
            </code>
          </pre>
          <CopyChip
            text={LIBRARY_SOURCE}
            labels={{ ...DESIGN_INSTALL.copy, idleAriaLabel: "Copy the Rust example" }}
            selectRef={libraryRef}
            className="copy-btn--quiet"
          />
        </div>
        <p className="design-small design-faint design-limits">{DESIGN_INSTALL.limits}</p>
      </div>
    </section>
  );
}

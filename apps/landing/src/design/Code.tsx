import type { CSSProperties } from "react";
import type { CodeLine } from "../content/design";

/** Lines whose parts stack on phones. A part that must keep a space before the next one ends with it. */
export function CodeLines({ lines, sign }: { lines: readonly CodeLine[]; sign?: string }) {
  return lines.map((line) => (
    <span
      key={line.parts.join("")}
      className="design-code-line"
      style={{ "--indent": line.indent } as CSSProperties}
    >
      {sign === undefined ? null : <span className="design-code-sign">{sign}</span>}
      <span className="design-code-text">
        {line.parts.map((part) => (
          <span key={part} className="design-code-part">
            {part}
          </span>
        ))}
      </span>
    </span>
  ));
}

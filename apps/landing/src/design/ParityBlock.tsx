import { DESIGN_PARITY } from "../content/design";

export function ParityBlock() {
  return (
    <section id="parity" className="design-section design-section--raised" aria-labelledby="design-parity-heading">
      <div className="design-inner">
        <h2 id="design-parity-heading" className="design-heading">
          {DESIGN_PARITY.titleStart} <span className="design-nowrap">{DESIGN_PARITY.titleEnd}</span>{" "}
          <span className="design-line design-faint">{DESIGN_PARITY.titleMuted}</span>
        </h2>
        <p className="design-body design-parity-body">{DESIGN_PARITY.body}</p>

        {/* Cell areas are the pixel counts of the six systems; the pin is 12,174 px at that same scale. */}
        <figure className="scale-figure">
          <figcaption className="sr-only">{DESIGN_PARITY.mapCaption}</figcaption>
          <ul className="scale-map">
            {DESIGN_PARITY.systems.map((system) => (
              <li key={system.id} className={`scale-cell scale-cell--${system.id}`}>
                {system.label}
              </li>
            ))}
          </ul>
          <div className="scale-note">
            <span className="scale-pin" aria-hidden="true" />
            <span className="scale-leader" aria-hidden="true" />
            <p>
              <strong>{DESIGN_PARITY.changed}</strong>
              <span>{DESIGN_PARITY.changedNote}</span>
            </p>
          </div>
        </figure>

        <p className="design-small design-split-note">{DESIGN_PARITY.splitNote}</p>
        <div className="split-bar" aria-hidden="true">
          {DESIGN_PARITY.split.map((part) => (
            <span key={part.id} className={`split-${part.id}`} style={{ flexGrow: part.pixels }} />
          ))}
        </div>
        <ul className="split-legend">
          {DESIGN_PARITY.split.map((part) => (
            <li key={part.id} style={{ flexGrow: part.pixels }}>
              <span className={`split-key split-${part.id}`} aria-hidden="true" />
              <div>
                <p className="split-px">{part.pixels.toLocaleString("en-US")} px</p>
                <p className="split-about">{part.about}</p>
                <p className="split-why">{part.why}</p>
              </div>
            </li>
          ))}
        </ul>

        <div className="design-notes">
          <p className="design-small design-faint">{DESIGN_PARITY.footnote}</p>
          <a href={DESIGN_PARITY.report.href} className="design-link" rel="noopener noreferrer">
            {DESIGN_PARITY.report.label}
          </a>
        </div>
      </div>
    </section>
  );
}

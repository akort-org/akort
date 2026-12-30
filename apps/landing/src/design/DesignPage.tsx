import { ArrowRightIcon, GitHubIcon } from "../components/Icons";
import { DESIGN_FORMAT, DESIGN_HERO, DESIGN_MCP } from "../content/design";
import { DESIGN_GITHUB_URL } from "../content/en";
import { DOCS_HREF } from "../docs/pages";
import { CodeLines } from "./Code";
import { InstallDesign } from "./InstallDesign";
import { ParityBlock } from "./ParityBlock";

function DesignHero() {
  return (
    <section className="design-hero" aria-labelledby="design-heading">
      <div className="design-inner">
        <h1 id="design-heading" className="design-display">
          <span className="design-line">{DESIGN_HERO.titleLine1}</span>{" "}
          <span className="design-line design-faint">
            {DESIGN_HERO.titleLine2}
            <span className="hero-pin" aria-hidden="true" />
            <span className="sr-only">.</span>
          </span>
        </h1>
        <div className="design-hero-copy">
          <p className="design-lead">{DESIGN_HERO.sub}</p>
          <div className="design-actions">
            <a href="#install" className="btn-primary design-btn">
              {DESIGN_HERO.installCta}
            </a>
            <a href={DESIGN_GITHUB_URL} className="btn-secondary design-btn" rel="noopener noreferrer">
              <GitHubIcon size={18} />
              {DESIGN_HERO.githubCta}
            </a>
            <a href={DOCS_HREF} className="design-docs-cta">
              {DESIGN_HERO.docsCta}
              <ArrowRightIcon size={16} />
            </a>
          </div>
        </div>
        <figure className="design-output">
          <figcaption className="design-output-bar">
            <code className="design-command">
              {"$ "}
              {DESIGN_HERO.command[0]}{" "}
              <span className="design-command-break" aria-hidden="true">
                \
              </span>
              <span className="design-command-rest">{DESIGN_HERO.command[1]}</span>
            </code>
            <span className="design-small">{DESIGN_HERO.commandNote}</span>
          </figcaption>
          <div className="design-picture">
            <img
              src="/design/plan.webp"
              alt={DESIGN_HERO.imageAlt}
              width={3024}
              height={1920}
              fetchPriority="high"
              decoding="async"
            />
          </div>
        </figure>
      </div>
    </section>
  );
}

function FormatBlock() {
  return (
    <section id="format" className="design-section" aria-labelledby="design-format-heading">
      <div className="design-inner design-split design-split--format">
        <div>
          <h2 id="design-format-heading" className="design-heading">
            <span className="design-line">{DESIGN_FORMAT.title}</span>{" "}
            <span className="design-line design-faint">{DESIGN_FORMAT.titleMuted}</span>
          </h2>
          <p className="design-body design-format-body">{DESIGN_FORMAT.body}</p>
        </div>
        <figure className="design-panel design-diff" aria-label={DESIGN_FORMAT.diffLabel}>
          <pre className="design-code">
            <code>
              <CodeLines lines={DESIGN_FORMAT.before} sign=" " />
              <del>
                <CodeLines lines={DESIGN_FORMAT.removed} sign="-" />
              </del>
              <ins>
                <CodeLines lines={DESIGN_FORMAT.added} sign="+" />
              </ins>
              <span className="design-code-tail">
                <CodeLines lines={DESIGN_FORMAT.after} sign=" " />
              </span>
            </code>
          </pre>
          <div className="design-cards">
            <img src="/design/card-before.webp" alt={DESIGN_FORMAT.beforeAlt} width={804} height={412} loading="lazy" />
            <ArrowRightIcon size={20} />
            <img src="/design/card-after.webp" alt={DESIGN_FORMAT.afterAlt} width={804} height={412} loading="lazy" />
          </div>
        </figure>
      </div>
    </section>
  );
}

function McpBlock() {
  return (
    <section
      id="agents"
      className="design-section design-section--raised design-section--compact"
      aria-labelledby="design-mcp-heading"
    >
      <div className="design-inner design-split design-split--mcp">
        <div>
          <h2 id="design-mcp-heading" className="design-subheading">
            <span className="design-line">{DESIGN_MCP.title[0]}</span>{" "}
            <span className="design-line">{DESIGN_MCP.title[1]}</span>
          </h2>
          <p className="design-body design-mcp-body">{DESIGN_MCP.body}</p>
        </div>
        <p className="design-panel design-mcp-command">
          <code>$ {DESIGN_MCP.command}</code>
        </p>
      </div>
    </section>
  );
}

export function DesignPage() {
  return (
    <>
      <DesignHero />
      <ParityBlock />
      <FormatBlock />
      <McpBlock />
      <InstallDesign />
    </>
  );
}

import { useEffect, useMemo, useState } from "react";
import { ArrowRightIcon, CloseIcon, MenuIcon } from "../components/Icons";
import { useActiveSection } from "../useActiveSection";
import { getDocContent } from "./content";
import { DocBlocks, DocInline } from "./DocBlocks";
import { DOC_PAGES, findDocPage, type DocPath } from "./pages";
import { DOC_PREVIEWS } from "./previews";

function DocsMenu({ path }: { path: DocPath }) {
  const { sections } = getDocContent(path);
  const links = useMemo(() => sections.map(({ id, title }) => ({ href: `#${id}`, title })), [sections]);
  const active = useActiveSection(links);
  const [open, setOpen] = useState(false);
  const page = findDocPage(path);

  useEffect(() => {
    if (!open) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpen(false);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [open]);

  return (
    <div className="docs-side">
      {/* Phones and tablets only */}
      <button
        type="button"
        className="docs-toggle"
        aria-expanded={open}
        aria-controls="docs-menu"
        onClick={() => setOpen((value) => !value)}
      >
        <span>
          Docs <span className="docs-toggle-page">/ {page?.label}</span>
        </span>
        {open ? <CloseIcon size={16} /> : <MenuIcon size={16} />}
      </button>
      <nav id="docs-menu" className="docs-menu" data-open={open || undefined} aria-label="Documentation">
        <ul>
          {DOC_PAGES.map((item) => (
            <li key={item.path}>
              <a
                href={item.path}
                className="docs-menu-page"
                aria-current={item.path === path ? "page" : undefined}
                onClick={() => setOpen(false)}
              >
                {item.label}
              </a>
              {item.path === path ? (
                <ul className="docs-menu-sections">
                  {links.map((link) => (
                    <li key={link.href}>
                      <a
                        href={link.href}
                        aria-current={active === link.href.slice(1) ? "location" : undefined}
                        onClick={() => setOpen(false)}
                      >
                        {link.title}
                      </a>
                    </li>
                  ))}
                </ul>
              ) : null}
            </li>
          ))}
        </ul>
      </nav>
    </div>
  );
}

export function DocsPage({ path }: { path: DocPath }) {
  const content = getDocContent(path);
  const index = DOC_PAGES.findIndex((page) => page.path === path);
  const previous = DOC_PAGES[index - 1];
  const next = DOC_PAGES[index + 1];

  return (
    <div className="docs">
      <DocsMenu path={path} />
      <article className="docs-article">
        <h1>
          <DocInline nodes={content.title} />
        </h1>
        {path === "/design/docs" ? (
          <p className="docs-tip">
            Prefer the terminal? Run <code>akort-design docs</code> (offline, built into the CLI).
          </p>
        ) : null}
        <DocBlocks blocks={content.intro} />
        {content.sections.map((section) => (
          <section key={section.id} id={section.id} aria-labelledby={`${section.id}--title`}>
            <h2 id={`${section.id}--title`}>
              <a href={`#${section.id}`} className="docs-anchor">
                <DocInline nodes={section.children} />
              </a>
            </h2>
            <DocBlocks
              blocks={section.blocks}
              linkTopics={path === "/design/docs" && section.id === "topics"}
              previews={DOC_PREVIEWS.filter((preview) => preview.path === path && preview.section === section.id)}
            />
          </section>
        ))}
        <nav className="docs-pager" aria-label="Previous and next page">
          {previous ? (
            <a href={previous.path} className="docs-pager-previous">
              <ArrowRightIcon size={16} />
              {previous.label}
            </a>
          ) : null}
          {next ? (
            <a href={next.path} className="docs-pager-next">
              {next.label}
              <ArrowRightIcon size={16} />
            </a>
          ) : null}
        </nav>
      </article>
    </div>
  );
}

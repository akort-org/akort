import { useEffect, useRef, useState } from "react";
import { Bento } from "./Bento";
import { PinBlockMark } from "./Brand";
import { MissionChapter, RoutingChapter } from "./Chapters";
import { ArrowRightIcon, CloseIcon, GitHubIcon, MenuIcon } from "./components/Icons";
import { getPageShell, SHELL_COPY } from "./content/shell";
import { DesignPage } from "./design/DesignPage";
import { DocsPage } from "./docs/DocsPage";
import { DOCS_HREF, findDocPage } from "./docs/pages";
import { Hero } from "./Hero";
import { Install } from "./Install";
import { useRoute } from "./navigation";
import { Economics } from "./routing/Economics";
import type { RoutePath } from "./routes";
import { useActiveSection } from "./useActiveSection";

// Must equal the shell.css breakpoint that shows .desktop-nav and hides .menu-toggle/.mobile-nav-root.
const DESKTOP_QUERY = "(min-width: 960px)";

export function App({ initialRoute }: { initialRoute: RoutePath }) {
  const { route, onLinkClick } = useRoute(initialRoute);
  const shell = getPageShell(route);
  const docPage = findDocPage(route);
  const onDesign = route !== "/";
  // "true" marks the area while one of its other pages is open.
  const designCurrent = route === "/design" ? "page" : docPage ? "true" : undefined;
  const [menuOpen, setMenuOpen] = useState(false);
  const menuButtonRef = useRef<HTMLButtonElement | null>(null);
  const active = useActiveSection(shell.nav);

  useEffect(() => {
    if (!menuOpen) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setMenuOpen(false);
        menuButtonRef.current?.focus();
      }
    };
    const desktop = window.matchMedia(DESKTOP_QUERY);
    const onChange = (event: MediaQueryListEvent) => {
      if (!event.matches) return;
      const focused = document.activeElement;
      const drawer = document.getElementById("mobile-nav-drawer");
      if (focused && (drawer?.contains(focused) || focused === menuButtonRef.current)) {
        const href = focused.getAttribute("href");
        const target =
          (href &&
            document.querySelector<HTMLElement>(
              `.desktop-nav a[href="${href}"], .header-cta[href="${href}"]`,
            )) ||
          document.querySelector<HTMLElement>(".brand-link");
        target?.focus({ preventScroll: true });
      }
      setMenuOpen(false);
    };
    const root = document.documentElement;
    const previousOverflow = root.style.overflow;
    root.style.overflow = "hidden";
    window.addEventListener("keydown", onKeyDown);
    desktop.addEventListener("change", onChange);
    return () => {
      root.style.overflow = previousOverflow;
      window.removeEventListener("keydown", onKeyDown);
      desktop.removeEventListener("change", onChange);
    };
  }, [menuOpen]);

  const closeMenuFromLink = () => {
    setMenuOpen(false);
    menuButtonRef.current?.focus({ preventScroll: true });
  };

  const navCurrent = (href: string) => {
    if (href === DOCS_HREF) return docPage ? "page" : undefined;
    return href === `#${active}` ? "location" : undefined;
  };

  return (
    <div id="top" className="page-root" onClick={onLinkClick}>
      <a className="skip-link" href="#main-content">
        {SHELL_COPY.skipToContent}
      </a>

      <header className="site-header">
        <div className="container header-inner">
          <a href={shell.brandHref} className="brand-link" aria-label={SHELL_COPY.brandHomeLabel}>
            <PinBlockMark size={24} decorative />
            <span className="brand-wordmark" aria-hidden="true">
              Akort
            </span>
          </a>

          <nav className="desktop-nav" aria-label={SHELL_COPY.primaryNavLabel}>
            {shell.nav.map((item) => (
              <a
                key={item.href}
                href={item.href}
                className="nav-link"
                aria-current={navCurrent(item.href)}
              >
                {item.label}
              </a>
            ))}
            <span className="nav-divider" aria-hidden="true" />
            <a
              href={SHELL_COPY.design.href}
              className="nav-link"
              aria-current={designCurrent}
            >
              {SHELL_COPY.design.label}
            </a>
          </nav>

          <div className="header-actions">
            <a
              href={shell.github.href}
              className="header-github"
              rel="noopener noreferrer"
              aria-label={shell.github.ariaLabel}
            >
              <span className="header-github-label">{shell.github.label}</span>
            </a>
            <a href={shell.ctaHref} className="header-cta">
              <span className={`${onDesign ? "btn-secondary" : "btn-primary"} header-cta-face`}>{SHELL_COPY.cta.label}</span>
            </a>
            <button
              ref={menuButtonRef}
              type="button"
              className="menu-toggle"
              aria-expanded={menuOpen}
              aria-controls="mobile-nav-drawer"
              aria-label={menuOpen ? SHELL_COPY.closeMenuLabel : SHELL_COPY.openMenuLabel}
              onClick={() => setMenuOpen((open) => !open)}
            >
              {menuOpen ? <CloseIcon size={20} /> : <MenuIcon size={20} />}
            </button>
          </div>
        </div>
      </header>

      <div className="mobile-nav-root" hidden={!menuOpen}>
        <div className="mobile-nav-scrim" aria-hidden="true" onClick={() => setMenuOpen(false)} />
        <nav id="mobile-nav-drawer" className="mobile-nav" aria-label={SHELL_COPY.mobileNavLabel}>
          <div className="container mobile-nav-inner">
            {shell.nav.map((item) => (
              <a
                key={item.href}
                href={item.href}
                className="mobile-nav-link"
                aria-current={navCurrent(item.href)}
                onClick={closeMenuFromLink}
              >
                <span>{item.label}</span>
                <ArrowRightIcon size={16} />
              </a>
            ))}
            <a
              href={SHELL_COPY.design.href}
              className="mobile-nav-link mobile-nav-link--page"
              aria-current={designCurrent}
              onClick={closeMenuFromLink}
            >
              <span>{SHELL_COPY.design.label}</span>
              <ArrowRightIcon size={16} />
            </a>
            <div className="mobile-nav-actions">
              <a href={shell.ctaHref} className="btn-primary mobile-nav-button" onClick={closeMenuFromLink}>
                {SHELL_COPY.cta.label}
              </a>
              <a
                href={shell.github.href}
                className="btn-secondary mobile-nav-button"
                rel="noopener noreferrer"
                onClick={closeMenuFromLink}
              >
                <GitHubIcon size={18} />
                {shell.github.label}
              </a>
            </div>
          </div>
        </nav>
      </div>

      <main id="main-content" tabIndex={-1} inert={menuOpen}>
        {docPage ? (
          <DocsPage key={docPage.path} path={docPage.path} />
        ) : onDesign ? (
          <DesignPage />
        ) : (
          <>
            <Hero />
            <MissionChapter />
            <RoutingChapter />
            <Economics />
            <Bento />
            <Install />
          </>
        )}
      </main>

      <footer className={onDesign ? "site-footer site-footer--design" : "site-footer"} inert={menuOpen}>
        <div className="container footer-inner">
          <div className="footer-notes">
            {shell.footer.notes.map((note) => (
              <p key={note.label} className="footer-note">
                {note.label}
                {note.license ? (
                  <>
                    {" · "}
                    <a href={note.license.href} className="footer-link" rel="noopener noreferrer">
                      {note.license.label}
                    </a>
                  </>
                ) : null}
              </p>
            ))}
          </div>
          <nav className="footer-links" aria-label={SHELL_COPY.footerNavLabel}>
            {shell.footer.links.map((item) => (
              <a key={item.href} href={item.href} className="footer-link" rel="noopener noreferrer">
                {item.label}
              </a>
            ))}
          </nav>
        </div>
      </footer>
    </div>
  );
}

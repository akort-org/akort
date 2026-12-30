import { useEffect, useRef, useState, type MouseEvent } from "react";
import { flushSync } from "react-dom";
import { isPageContentLoaded, loadPageContent } from "./docs/content";
import { applyRouteHead, matchRoute, type RoutePath } from "./routes";

function scrollToHash(hash: string) {
  const target = hash ? document.getElementById(decodeURIComponent(hash.slice(1))) : null;
  if (target) target.scrollIntoView({ behavior: "instant", block: "start" });
  else window.scrollTo({ top: 0, behavior: "instant" });
}

/** The browser restores the scroll position right after "popstate"; smooth scrolling would animate that. */
function jumpWithoutAnimation() {
  const { style } = document.documentElement;
  style.scrollBehavior = "auto";
  window.setTimeout(() => style.removeProperty("scroll-behavior"), 100);
}

/** Swaps pages in place for links between them; every other link stays with the browser. */
export function useRoute(initialRoute: RoutePath) {
  const [route, setRoute] = useState<RoutePath>(initialRoute);
  const shown = useRef(initialRoute);
  // Counts navigations, so that a page that loads late cannot replace a newer choice.
  const latest = useRef(0);

  const show = (next: RoutePath) => {
    shown.current = next;
    // Render at once: the caller, or the browser going back, scrolls in the new page next.
    flushSync(() => setRoute(next));
    applyRouteHead(next);
  };

  useEffect(() => {
    const onPopState = () => {
      jumpWithoutAnimation();
      const visit = ++latest.current;
      const next = matchRoute(window.location.pathname);
      if (next === null || next === shown.current) return;
      if (isPageContentLoaded(next)) {
        show(next);
        return;
      }
      loadPageContent(next).then(
        () => {
          if (visit !== latest.current) return;
          show(next);
          scrollToHash(window.location.hash);
        },
        (error: unknown) => {
          console.warn("Page content failed to load; reloading the page", error);
          if (visit === latest.current) window.location.reload();
        },
      );
    };
    window.addEventListener("popstate", onPopState);
    return () => window.removeEventListener("popstate", onPopState);
  }, []);

  const open = (next: RoutePath, url: URL) => {
    window.history.pushState(null, "", url);
    show(next);
    document.getElementById("main-content")?.focus({ preventScroll: true });
    scrollToHash(url.hash);
  };

  const onLinkClick = (event: MouseEvent<HTMLElement>) => {
    if (event.defaultPrevented || event.button !== 0) return;
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    const link = (event.target as Element).closest<HTMLAnchorElement>("a[href]");
    if (!link || link.target || link.hasAttribute("download")) return;
    const url = new URL(link.href);
    if (url.origin !== window.location.origin) return;
    const next = matchRoute(url.pathname);
    if (next === null || (next === shown.current && url.hash)) return;

    event.preventDefault();
    const visit = ++latest.current;
    if (next === shown.current) {
      scrollToHash("");
    } else if (isPageContentLoaded(next)) {
      open(next, url);
    } else {
      loadPageContent(next).then(
        () => {
          if (visit === latest.current) open(next, url);
        },
        (error: unknown) => {
          console.warn("Page content failed to load; opening the page from the server", error);
          if (visit === latest.current) window.location.assign(url);
        },
      );
    }
  };

  return { route, onLinkClick };
}

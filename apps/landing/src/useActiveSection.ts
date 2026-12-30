import { useEffect, useState } from "react";

/** The id of the section in the middle of the screen. `nav` must keep its identity between renders. */
export function useActiveSection(nav: readonly { readonly href: string }[]) {
  const [active, setActive] = useState<string | null>(null);

  useEffect(() => {
    setActive(null);
    const ids = nav.map((item) => item.href.slice(1));
    const elements = ids.flatMap((id) => {
      const element = document.getElementById(id);
      return element ? [element] : [];
    });
    if (elements.length === 0 || typeof IntersectionObserver === "undefined") return;
    const visible = new Set<string>();
    const observer = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          if (entry.isIntersecting) visible.add(entry.target.id);
          else visible.delete(entry.target.id);
        }
        setActive(ids.find((id) => visible.has(id)) ?? null);
      },
      { rootMargin: "-40% 0px -55% 0px" },
    );
    for (const element of elements) observer.observe(element);
    return () => observer.disconnect();
  }, [nav]);

  return active;
}

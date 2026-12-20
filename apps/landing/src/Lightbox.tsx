import { useEffect, useRef, type MouseEvent } from "react";
import { CloseIcon } from "./components/Icons";
import type { ShowcaseSlug } from "./content/en";
import { LIGHTBOX_COPY } from "./content/hero";

export function Lightbox({
  slug,
  alt,
  caption,
  onClose,
}: {
  slug: ShowcaseSlug;
  alt: string;
  caption?: string;
  onClose: () => void;
}) {
  const dialogRef = useRef<HTMLDialogElement | null>(null);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (!dialog) return;
    if (!dialog.open) dialog.showModal();
    const root = document.documentElement;
    const previousOverflow = root.style.overflow;
    const previousPadding = root.style.paddingRight;
    const scrollbar = window.innerWidth - root.clientWidth;
    root.style.overflow = "hidden";
    if (scrollbar > 0) root.style.paddingRight = `${scrollbar}px`;
    return () => {
      root.style.overflow = previousOverflow;
      root.style.paddingRight = previousPadding;
    };
  }, []);

  function handleBackdropClick(event: MouseEvent<HTMLDialogElement>) {
    if (event.target === event.currentTarget) event.currentTarget.close();
  }

  return (
    <dialog
      ref={dialogRef}
      className="lightbox"
      aria-label={LIGHTBOX_COPY.dialogLabel}
      onClose={onClose}
      onClick={handleBackdropClick}
    >
      <div className="lightbox-panel">
        <div className="lightbox-bar">
          <p className="lightbox-hint mono">{LIGHTBOX_COPY.hint}</p>
          <button
            type="button"
            className="lightbox-btn"
            autoFocus
            onClick={() => dialogRef.current?.close()}
          >
            <CloseIcon size={18} />
            <span className="sr-only">{LIGHTBOX_COPY.close}</span>
          </button>
        </div>

        <div className="lightbox-viewport" tabIndex={0} role="region" aria-label={alt}>
          <img src={`/screenshots/${slug}.png`} alt={alt} width={1440} height={900} />
        </div>

        {caption ? (
          <div className="lightbox-foot">
            <p className="lightbox-caption">{caption}</p>
          </div>
        ) : null}
      </div>
    </dialog>
  );
}

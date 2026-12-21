import { useEffect, useRef, useState, type RefObject } from "react";
import { CheckIcon, CopyIcon } from "./components/Icons";

const RESET_MS = 2000;

export interface CopyChipLabels {
  idle: string;
  copied: string;
  failed: string;
  idleAriaLabel: string;
  copiedAnnounce: string;
  failedAnnounce: string;
}

export function selectFallbackTarget(target: HTMLElement | null | undefined): boolean {
  if (!target || target.closest("[hidden]")) return false;
  const range = document.createRange();
  range.selectNodeContents(target);
  const selection = window.getSelection();
  selection?.removeAllRanges();
  selection?.addRange(range);
  return true;
}

export function CopyChip({
  text,
  labels,
  selectRef,
  className = "",
}: {
  text: string;
  labels: CopyChipLabels;
  selectRef?: RefObject<HTMLElement | null>;
  className?: string;
}) {
  const [state, setState] = useState<"idle" | "copied" | "failed">("idle");
  const resetTimer = useRef<number | undefined>(undefined);

  useEffect(() => () => window.clearTimeout(resetTimer.current), []);

  function settle(next: "copied" | "failed") {
    setState(next);
    window.clearTimeout(resetTimer.current);
    resetTimer.current = window.setTimeout(() => setState("idle"), RESET_MS);
  }

  async function handleCopy() {
    try {
      if (!navigator.clipboard || typeof navigator.clipboard.writeText !== "function") {
        throw new Error("Clipboard unavailable");
      }
      await navigator.clipboard.writeText(text);
      settle("copied");
    } catch {
      const target = selectRef?.current;
      if (target?.closest("[hidden]")) return;
      settle("failed");
      selectFallbackTarget(target);
    }
  }

  const visible = state === "copied" ? labels.copied : state === "failed" ? labels.failed : labels.idle;

  return (
    <>
      <button
        type="button"
        className={`copy-btn ${className}`.trim()}
        data-state={state}
        aria-label={state === "idle" ? labels.idleAriaLabel : undefined}
        onClick={() => void handleCopy()}
      >
        {state === "copied" ? <CheckIcon size={16} /> : <CopyIcon size={16} />}
        <span className="copy-btn-label">{visible}</span>
      </button>
      <span className="sr-only" role="status" aria-live="polite" aria-atomic="true">
        {state === "copied" ? labels.copiedAnnounce : state === "failed" ? labels.failedAnnounce : ""}
      </span>
    </>
  );
}

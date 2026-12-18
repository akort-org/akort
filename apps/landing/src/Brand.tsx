/// <reference types="vite/client" />
import type { ImgHTMLAttributes } from "react";
import markAccentUrl from "../../../brand/mark-accent.svg";

interface MarkProps extends Omit<ImgHTMLAttributes<HTMLImageElement>, "src" | "alt" | "width" | "height"> {
  size?: number;
  decorative?: boolean;
  label?: string;
}

export function PinBlockMark({ size = 24, decorative = true, label = "Akort", className, ...rest }: MarkProps) {
  return (
    <img
      src={markAccentUrl}
      width={size}
      height={size}
      alt={decorative ? "" : label}
      aria-hidden={decorative ? "true" : undefined}
      decoding="async"
      draggable={false}
      className={className}
      {...rest}
    />
  );
}

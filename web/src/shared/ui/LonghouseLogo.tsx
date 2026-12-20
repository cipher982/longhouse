import type { ImgHTMLAttributes } from "react";
import fullSvg from "../../../branding/longhouse-logo-dark.svg?raw";
import smallSvg from "../../../branding/longhouse-micro-dark.svg?raw";

interface LonghouseLogoProps extends Omit<ImgHTMLAttributes<HTMLImageElement>, "src" | "alt" | "width" | "height"> {
  size?: number;
}

// The prerenderer cannot serve Vite source paths. Embed the same SVG in both renders.
const mark = `data:image/svg+xml,${encodeURIComponent(fullSvg)}`;
const micro = `data:image/svg+xml,${encodeURIComponent(smallSvg)}`;

// At navigation sizes the fine cuts disappear. Use the favicon drawing there.
export function LonghouseLogo({ size = 200, ...props }: LonghouseLogoProps) {
  return <img src={size <= 24 ? micro : mark} alt="Longhouse" width={size} height={size} {...props} />;
}

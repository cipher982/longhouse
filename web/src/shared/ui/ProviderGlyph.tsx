import { useId } from "react";
import {
  lookupProviderBrand,
  hexToRgb,
  parseHexAlpha,
  normalizeProviderKey,
  providerDisplayName,
} from "@/generated/provider-brands";

/**
 * Provider brand glyphs — real logo marks for the AI coding agents Longhouse
 * supports. Single source of truth for how a provider is drawn anywhere in the
 * web app (timeline rows, pickers, session header, landing, observability).
 *
 * Two channels of color, deliberately non-overlapping:
 *   • the glyph carries PROVIDER IDENTITY (the provider's real brand color)
 *   • runtime/status color lives elsewhere (the live dot), never on the glyph
 *
 * Colors and rendering rules are driven by config/provider-brands.json.
 */

export type ProviderGlyphTone = "brand" | "mono";

/** OpenAI / Codex — monochrome knot mark (simple-icons). Single path, uses currentColor. */
function OpenAIMark() {
  return (
    <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true" focusable="false">
      <path d="M22.2819 9.8211a5.9847 5.9847 0 0 0-.5157-4.9108 6.0462 6.0462 0 0 0-6.5098-2.9A6.0651 6.0651 0 0 0 4.9807 4.1818a5.9847 5.9847 0 0 0-3.9977 2.9 6.0462 6.0462 0 0 0 .7427 7.0966 5.98 5.98 0 0 0 .511 4.9107 6.051 6.051 0 0 0 6.5146 2.9001A5.9847 5.9847 0 0 0 13.2599 24a6.0557 6.0557 0 0 0 5.7718-4.2058 5.9894 5.9894 0 0 0 3.9977-2.9001 6.0557 6.0557 0 0 0-.7475-7.0729zm-9.022 12.6081a4.4755 4.4755 0 0 1-2.8764-1.0408l.1419-.0804 4.7783-2.7582a.7948.7948 0 0 0 .3927-.6813v-6.7369l2.02 1.1686a.071.071 0 0 1 .038.052v5.5826a4.504 4.504 0 0 1-4.4945 4.4944zm-9.6607-4.1254a4.4708 4.4708 0 0 1-.5346-3.0137l.142.0852 4.783 2.7582a.7712.7712 0 0 0 .7806 0l5.8428-3.3685v2.3324a.0804.0804 0 0 1-.0332.0615L9.74 19.9502a4.4992 4.4992 0 0 1-6.1408-1.6464zM2.3408 7.8956a4.485 4.485 0 0 1 2.3655-1.9728V11.6a.7664.7664 0 0 0 .3879.6765l5.8144 3.3543-2.0201 1.1685a.0757.0757 0 0 1-.071 0l-4.8303-2.7865A4.504 4.504 0 0 1 2.3408 7.872zm16.5963 3.8558L13.1038 8.364 15.1192 7.2a.0757.0757 0 0 1 .071 0l4.8303 2.7913a4.4944 4.4944 0 0 1-.6765 8.1042v-5.6772a.79.79 0 0 0-.407-.667zm2.0107-3.0231l-.142-.0852-4.7735-2.7818a.7759.7759 0 0 0-.7854 0L9.409 9.2297V6.8974a.0662.0662 0 0 1 .0284-.0615l4.8303-2.7866a4.4992 4.4992 0 0 1 6.6802 4.66zM8.3065 12.863l-2.02-1.1638a.0804.0804 0 0 1-.038-.0567V6.0742a4.4992 4.4992 0 0 1 7.3757-3.4537l-.142.0805L8.704 5.459a.7948.7948 0 0 0-.3927.6813zm1.0976-2.3654l2.602-1.4998 2.6069 1.4998v2.9994l-2.5974 1.4997-2.6067-1.4997Z" />
    </svg>
  );
}

/** Claude — terracotta sunburst (simple-icons). Single path, uses currentColor. */
function ClaudeMark() {
  return (
    <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true" focusable="false">
      <path d="m4.7144 15.9555 4.7174-2.6471.079-.2307-.079-.1275h-.2307l-.7893-.0486-2.6956-.0729-2.3375-.0971-2.2646-.1214-.5707-.1215-.5343-.7042.0546-.3522.4797-.3218.686.0608 1.5179.1032 2.2767.1578 1.6514.0972 2.4468.255h.3886l.0546-.1579-.1336-.0971-.1032-.0972L6.973 9.8356l-2.55-1.6879-1.3356-.9714-.7225-.4918-.3643-.4614-.1578-1.0078.6557-.7225.8803.0607.2246.0607.8925.686 1.9064 1.4754 2.4893 1.8336.3643.3035.1457-.1032.0182-.0728-.164-.2733-1.3539-2.4467-1.445-2.4893-.6435-1.032-.17-.6194c-.0607-.255-.1032-.4674-.1032-.7285L6.287.1335 6.6997 0l.9957.1336.419.3642.6192 1.4147 1.0018 2.2282 1.5543 3.0296.4553.8985.2429.8318.091.255h.1579v-.1457l.1275-1.706.2368-2.0947.2307-2.6957.0789-.7589.3764-.9107.7468-.4918.5828.2793.4797.686-.0668.4433-.2853 1.8517-.5586 2.9021-.3643 1.9429h.2125l.2429-.2429.9835-1.3053 1.6514-2.0643.7286-.8196.85-.9046.5464-.4311h1.0321l.759 1.1293-.34 1.1657-1.0625 1.3478-.8804 1.1414-1.2628 1.7-.7893 1.36.0729.1093.1882-.0183 2.8535-.607 1.5421-.2794 1.8396-.3157.8318.3886.091.3946-.3278.8075-1.967.4857-2.3072.4614-3.4364.8136-.0425.0304.0486.0607 1.5482.1457.6618.0364h1.621l3.0175.2247.7892.522.4736.6376-.079.4857-1.2142.6193-1.6393-.3886-3.825-.9107-1.3113-.3279h-.1822v.1093l1.0929 1.0686 2.0035 1.8092 2.5075 2.3314.1275.5768-.3218.4554-.34-.0486-2.2039-1.6575-.85-.7468-1.9246-1.621h-.1275v.17l.4432.6496 2.3436 3.5214.1214 1.0807-.17.3521-.6071.2125-.6679-.1214-1.3721-1.9246L14.38 17.959l-1.1414-1.9428-.1397.079-.674 7.2552-.3156.3703-.7286.2793-.6071-.4614-.3218-.7468.3218-1.4753.3886-1.9246.3157-1.53.2853-1.9004.17-.6314-.0121-.0425-.1397.0182-1.4328 1.9672-2.1796 2.9446-1.7243 1.8456-.4128.164-.7164-.3704.0667-.6618.4008-.5889 2.386-3.0357 1.4389-1.882.929-1.0868-.0062-.1579h-.0546l-6.3385 4.1164-1.1293.1457-.4857-.4554.0608-.7467.2307-.2429 1.9064-1.3114Z" />
    </svg>
  );
}

/** Pi — the official three-color mark from pi.dev, reduced for small UI. */
function PiMark({ mono }: { mono: boolean }) {
  return (
    <svg viewBox="165.29 165.29 469.43 469.43" aria-hidden="true" focusable="false">
      <path fill={mono ? "currentColor" : "#F09082"} d="M165.29 165.29H517.36V400H400V282.65H165.29Z" />
      <path fill={mono ? "currentColor" : "#4D9ABF"} d="M165.29 282.65H282.65V400H400V517.36H282.65V634.72H165.29Z" />
      <path fill={mono ? "currentColor" : "#F1BE58"} d="M517.36 400H634.72V634.72H517.36Z" />
    </svg>
  );
}

/** OMP — official mark from https://omp.sh/favicon.svg. */
function OMPMark({ mono }: { mono: boolean }) {
  const gradientId = `omp-mark-${useId().replace(/:/g, "")}`;
  return (
    <svg viewBox="0 0 64 64" aria-hidden="true" focusable="false">
      {!mono && (
        <defs>
          <linearGradient id={gradientId} x1="0" y1="0" x2="1" y2="1">
            <stop offset="0" stopColor="#ED4ABF" />
            <stop offset="0.5" stopColor="#9B4DFF" />
            <stop offset="1" stopColor="#5AD8E6" />
          </linearGradient>
        </defs>
      )}
      {!mono && <rect width="64" height="64" rx="12" fill="#0F0A14" />}
      <path
        fill={mono ? "currentColor" : `url(#${gradientId})`}
        d="M14 16h36v8H40v32h-8V24h-6v22h-8V24h-4z"
      />
    </svg>
  );
}

/** Z.ai — a compact geometric Z with a spark, kept distinct from the terminal fallback. */
function ZaiMark() {
  return (
    <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true" focusable="false">
      <path d="M4 5h16v3.1L9 16h11v3H4v-3.1L15 8H4V5Z" />
      <path d="m18.2 2 .65 1.55L20.4 4.2l-1.55.65-.65 1.55-.65-1.55L16 4.2l1.55-.65L18.2 2Z" />
    </svg>
  );
}

/** OpenCode — grayscale bracket/window frame mark. */
function OpenCodeMark() {
  return (
    <svg viewBox="0 0 512 512" fill="currentColor" aria-hidden="true" focusable="false">
      <path opacity="0.55" d="M320 224V352H192V224H320Z" />
      <path fillRule="evenodd" clipRule="evenodd" d="M384 416H128V96H384V416ZM320 160H192V352H320V160Z" />
    </svg>
  );
}


/** Antigravity — Google's arch mark, monochrome variant (lobehub icons). */
function AntigravityMark() {
  return (
    <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true" focusable="false">
      <path d="M21.751 22.607c1.34 1.005 3.35.335 1.508-1.508C17.73 15.74 18.904 1 12.037 1 5.17 1 6.342 15.74.815 21.1c-2.01 2.009.167 2.511 1.507 1.506 5.192-3.517 4.857-9.714 9.715-9.714 4.857 0 4.522 6.197 9.714 9.715z" />
    </svg>
  );
}

/**
 * Cursor — official 2D cube mark from cursor.com/brand (square avatar / favicon).
 * Remapped from brand-logo-8.svg into a 24×24 currentColor path.
 */
function CursorMark() {
  return (
    <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true" focusable="false">
      <path d="M19.201 7.497L12.355 3.545C12.135 3.418 11.864 3.418 11.644 3.545L4.799 7.497C4.614 7.604 4.5 7.801 4.5 8.015V15.985C4.5 16.199 4.614 16.396 4.799 16.503L11.645 20.455C11.864 20.582 12.136 20.582 12.355 20.455L19.201 16.503C19.386 16.396 19.5 16.199 19.5 15.985V8.015C19.5 7.801 19.386 7.604 19.201 7.497H19.201ZM18.771 8.335L12.162 19.781C12.118 19.858 12 19.827 12 19.737V12.242C12 12.093 11.92 11.954 11.79 11.879L5.299 8.132C5.222 8.087 5.254 7.969 5.343 7.969H18.56C18.748 7.969 18.865 8.172 18.771 8.335H18.771V8.335Z" />
    </svg>
  );
}

/** Grok Build — xAI's official mark from grok.com/product/build. */
function GrokMark() {
  return (
    <svg viewBox="-1 -2 36 36" fill="currentColor" aria-hidden="true" focusable="false">
      <path d="M13.374 20.5407L24.4555 12.3506C24.9988 11.9491 25.7753 12.1057 26.0342 12.7294C27.3966 16.0185 26.7879 19.9712 24.0772 22.6851C21.3666 25.3989 17.595 25.9941 14.1477 24.6386L10.3818 26.3843C15.7832 30.0806 22.3422 29.1665 26.4409 25.0601C29.692 21.8051 30.6989 17.3683 29.7574 13.3673L29.7659 13.3758C28.4006 7.49809 30.1016 5.14871 33.5859 0.344576C33.6683 0.230667 33.7508 0.116757 33.8333 0L29.2482 4.59055V4.57631L13.3712 20.5436Z" />
      <path d="M11.0867 22.5312C7.20979 18.8234 7.87821 13.0852 11.1862 9.77618C13.6323 7.3271 17.64 6.32755 21.1385 7.79698L24.8959 6.05986C24.219 5.57005 23.3514 5.04322 22.3559 4.67301C17.8562 2.81914 12.469 3.7418 8.81115 7.40114C5.29271 10.9238 4.18626 16.3402 6.08628 20.9621C7.5056 24.4164 5.17893 26.8597 2.8352 29.3259C2.00465 30.2001 1.17126 31.0744 0.5 31.9999L11.0838 22.534Z" />
    </svg>
  );
}

/** Fallback for unknown providers — a simple terminal/code chevron. */
function FallbackMark() {
  return (
    <svg viewBox="0 0 24 24" fill="none" aria-hidden="true" focusable="false">
      <path d="m8 9 3 3-3 3" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" />
      <path d="M13 15h3" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

export type ProviderGlyphProps = {
  provider: string | null | undefined;
  /** Glyph diameter in px (the chip is sized to this). Default 18. */
  size?: number;
  /** "chip" wraps the mark in a tinted rounded square; "bare" draws just the mark. */
  variant?: "chip" | "bare";
  /** "brand" uses the provider's real color; "mono" forces a neutral tint. */
  tone?: ProviderGlyphTone;
  className?: string;
  style?: React.CSSProperties;
};

function MarkFor(provider: string, tone: ProviderGlyphTone) {
  const mono = tone === "mono";
  switch (provider) {
    case "codex":
    case "openai":
      return <OpenAIMark />;
    case "claude":
      return <ClaudeMark />;
    case "opencode":
      return <OpenCodeMark />;
    case "antigravity":
      return <AntigravityMark />;
    case "cursor":
      return <CursorMark />;
    case "pi":
      return <PiMark mono={mono} />;
    case "omp":
      return <OMPMark mono={mono} />;
    case "zai":
      return <ZaiMark />;
    case "grok":
      return <GrokMark />;
    default:
      return <FallbackMark />;
  }
}

function resolveChipColor(
  type: string,
  colorHex: string | null,
  alpha: number | null,
  brandHex: string,
): string {
  if (type === "solid" && colorHex) {
    const rgb = hexToRgb(colorHex);
    const a = parseHexAlpha(colorHex);
    return `rgba(${rgb}, ${a})`;
  }
  return `rgba(${hexToRgb(brandHex)}, ${alpha ?? 0.16})`;
}

/**
 * Render a provider's brand glyph. Drop-in anywhere a provider is shown.
 */
export function ProviderGlyph({
  provider,
  size = 18,
  variant = "chip",
  tone = "brand",
  className,
  style,
}: ProviderGlyphProps) {
  const key = normalizeProviderKey(provider ?? "");
  const config = lookupProviderBrand(provider);
  const title = providerDisplayName(provider);
  const monoFallback = "var(--color-text-secondary)";

  const markColor =
    tone === "mono"
      ? monoFallback
      : config.glyphStyle === "template" && config.markColor
        ? config.markColor
        : config.brand;

  const markPx = Math.round(size * (variant === "chip" ? 0.66 : 1));

  const mark = (
    <span
      style={{
        display: "inline-flex",
        width: markPx,
        height: markPx,
        color: markColor,
        lineHeight: 0,
      }}
    >
      {MarkFor(key, tone)}
    </span>
  );

  if (variant === "bare") {
    return (
      <span
        className={className}
        style={{ display: "inline-flex", width: size, height: size, alignItems: "center", justifyContent: "center", ...style }}
        aria-label={title}
        role="img"
      >
        {mark}
      </span>
    );
  }

  const chipBg = resolveChipColor(
    config.chipFillType,
    config.chipFillColor,
    config.chipFillAlpha,
    config.brand,
  );
  const chipBorder = resolveChipColor(
    config.chipStrokeType,
    config.chipStrokeColor,
    config.chipStrokeAlpha,
    config.brand,
  );
  const corner = Math.max(4, Math.round(size * config.cornerRadiusFactor));

  return (
    <span
      className={className}
      style={{
        display: "inline-flex",
        width: size,
        height: size,
        alignItems: "center",
        justifyContent: "center",
        borderRadius: corner,
        background: chipBg,
        boxShadow: `inset 0 0 0 0.5px ${chipBorder}`,
        flex: "0 0 auto",
        ...style,
      }}
      aria-label={title}
      role="img"
      title={title}
    >
      {mark}
    </span>
  );
}

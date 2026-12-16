import React from "react";
import { AbsoluteFill, Img, staticFile } from "remotion";
import { TerminalGrid } from "../terminal/TerminalGrid";
import { HANDOFF } from "../demo/story";
import { claudeHandoff } from "../demo/recordings";

export const ink = "#110e0d",
  ivory = "#fff4da",
  gold = "#ffc568",
  fire = "#ff602b",
  paper = "#faf6eb";
export const serif = "Fraunces, Georgia, serif";
export const mono = "Jet, monospace";
export const unit = (u: number) => Math.max(0, Math.min(1, u));
export const rise = (t: number, length = 0.6) => 1 - (1 - unit(t / length)) ** 4;
export const glide = (t: number, length: number) => (1 - Math.cos(Math.PI * unit(t / length))) / 2;
export const at = (left: number, top: number, width?: number, height?: number): React.CSSProperties => ({
  position: "absolute",
  left,
  top,
  width,
  height,
});
export type Source = { real: boolean; native: boolean; pictures?: Record<string, string>; send?: { x: number; y: number } };
export const PrivateFrames = React.createContext<Record<string, string> | undefined>(undefined);

function usePicture(name: string) {
  const pictures = React.useContext(PrivateFrames);
  if (pictures && !pictures[name]) throw Error("Missing private capture: " + name);
  return pictures ? pictures[name] : staticFile(name + ".png");
}

export function Brand({ x, y, size = 40, url = true }: { x: number; y: number; size?: number; url?: boolean }) {
  return (
    <div
      style={{
        ...at(x, y),
        display: "flex",
        alignItems: "center",
        gap: size * 0.28,
        color: ink,
        fontFamily: serif,
        fontWeight: 620,
        fontSize: size,
        letterSpacing: "-.045em",
        whiteSpace: "nowrap",
      }}
    >
      <Img src={staticFile("mark.svg")} style={{ width: size * 1.08 }} />
      {url ? "longhouse.ai" : "Longhouse"}
    </div>
  );
}

// Each caption is one continuous piece of text. Let the available measure
// determine the line breaks, including when the private replay changes it.
export function Text({
  x,
  y,
  w,
  size,
  children,
  font = "Inter",
  weight = 510,
}: {
  x: number;
  y: number;
  w: number;
  size: number;
  children: string;
  font?: string;
  weight?: number;
}) {
  return (
    <div
      style={{
        ...at(x, y, w),
        fontFamily: font,
        fontSize: size,
        fontWeight: weight,
        color: ink,
        lineHeight: 1.09,
        letterSpacing: font === serif ? "-.018em" : font === mono ? "-.025em" : "-.035em",
        wordSpacing: font === serif ? ".075em" : undefined,
        textWrap: "pretty",
      }}
    >
      {children}
    </div>
  );
}

export function CabinArt({ x, y, w }: { x: number; y: number; w: number }) {
  return <Img src={staticFile("cabin.webp")} style={{ ...at(x, y, w), mixBlendMode: "multiply" }} />;
}

export const ochre = "#ffbd48";
export const sage = "#becdb8";
export const blue = "#b7cfe2";
export const phoneHeight = (source: Source, w: number) => w * (source.native ? 2622 / 1206 : 660 / 402);

const terminal = {
  ...claudeHandoff,
  rowPool: claudeHandoff.rowPool.map((row) =>
    row.map((run) => ({
      ...run,
      text: run.text.replaceAll("\u2014", "-").replaceAll("/tmp/demo-repo", "~/ws/demo-repo"),
    })),
  ),
};

export const grid = { width: 1200, border: 2, inset: 40, title: 74, gap: 20, cellW: 17.4, cellH: 35 };

export function Terminal({ time, x, y, w, angle = 0 }: { time: number; x: number; y: number; w: number; angle?: number }) {
  return (
    <div
      style={{
        ...at(x, y, grid.width, 623),
        transformOrigin: "top left",
        transform: `rotate(${angle}deg) scale(${w / grid.width})`,
        padding: `0 ${grid.inset}px`,
        borderRadius: 32,
        border: `${grid.border}px solid #927366`,
        background: "#141112",
        boxShadow: "0 14px 38px #271d1229",
      }}
    >
      <div
        style={{
          height: grid.title,
          display: "flex",
          alignItems: "center",
          gap: 12,
          borderBottom: "1px solid #fff2",
          marginBottom: grid.gap,
        }}
      >
        {[fire, gold, "#70c79a"].map((c) => (
          <div key={c} style={{ background: c, width: 16, height: 16, borderRadius: 16 }} />
        ))}
        <span style={{ font: "23px Jet", color: ivory, marginLeft: 22 }}>Claude Code · demo-repo</span>
      </div>
      <TerminalGrid timeline={terminal} tSec={time} cellW={grid.cellW} cellH={grid.cellH} fontFamily={mono} />
    </div>
  );
}

// Position of the composited up-arrow, including the composer's inset.
export const phoneSend = { x: 0.16 + 0.675 + 0.092 / 2, y: 0.856, offset: 0.087 + 0.092 / 2 };

export function Phone({
  n,
  x,
  y,
  w,
  light = false,
  angle = 0,
  source,
  checkout = false,
  tap = -10,
}: {
  n: number;
  x: number;
  y: number;
  w: number;
  light?: boolean;
  angle?: number;
  source: Source;
  checkout?: boolean;
  tap?: number;
}) {
  const h = phoneHeight(source, w);
  const radius = w * 0.143;
  const a = unit(tap / 0.48);
  const followUp = checkout ? "Try 100 runs in random order." : HANDOFF.prompt;
  return (
    <div
      style={{
        ...at(x, y, w, h),
        transform: `rotate(${angle}deg)`,
        borderRadius: radius,
        background: "#090807",
        boxShadow: `0 0 0 ${w * 0.013}px #070707,0 0 0 ${w * 0.017}px #887461,0 0 0 ${w * 0.02}px #28231f,0 22px 44px #1a09082b`,
        overflow: "hidden",
      }}
    >
      <Img
        src={usePicture(`${checkout && !source.real ? "checkout" : light ? "light" : "dark"}-${n}`)}
        style={{ width: w, height: h }}
      />
      {source.native && (
        <div style={{ ...at(w * 0.345, w * 0.033, w * 0.31, w * 0.085), borderRadius: w * 0.05, background: "black" }} />
      )}
      {source.native && tap > -1.55 && n === 3 && tap < 0.2 && (
        <div
          style={{
            ...at(w * 0.16, h * 0.856, w * 0.65, w * 0.174),
            borderRadius: w * 0.057,
            background: light ? "#eadfcb" : "#0b0908",
            color: light ? ink : ivory,
            fontSize: w * 0.04,
            letterSpacing: "-.016em",
            lineHeight: 1.18,
            padding: w * 0.02,
          }}
        >
          {followUp.slice(0, Math.round(unit((tap + 1.55) / 1.28) * followUp.length))}
          {tap < 0 && <span style={{ color: "#da8212" }}>▏</span>}
          <div
            style={{
              ...at(w * 0.675, w * 0.087, w * 0.092, w * 0.092),
              borderRadius: "50%",
              textAlign: "center",
              lineHeight: 1.68,
              fontWeight: 700,
              fontSize: w * 0.051,
              background: gold,
              color: ink,
            }}
          >
            ↑
          </div>
        </div>
      )}
      {source.native && a > 0 && a < 1 && (
        <div
          style={{
            ...at(w * phoneSend.x, h * phoneSend.y + w * phoneSend.offset, w * 0.16, w * 0.16),
            background: "#ff893477",
            border: "4px solid #f86a10",
            borderRadius: "50%",
            transform: `translate(-50%,-50%) scale(${0.25 + 2 * rise(a, 1)})`,
            opacity: 1 - a,
          }}
        />
      )}
    </div>
  );
}

export function Web({
  name,
  x,
  y,
  w,
  h = (w * 9) / 16,
  pointer,
  click = -1,
}: {
  name: string;
  x: number;
  y: number;
  w: number;
  h?: number;
  pointer?: number[];
  click?: number;
}) {
  const a = unit(click / 0.4);
  return (
    <div
      style={{
        ...at(x, y, w, h),
        borderRadius: w * 0.019,
        overflow: "hidden",
        boxShadow: "0 14px 38px #271d1229",
      }}
    >
      <Img src={usePicture(name)} style={{ width: w }} />
      {pointer && (
        <div style={at(w * pointer[0], w * pointer[1])}>
          {a > 0 && a < 1 && (
            <div
              style={{
                ...at(-50, -50, 100, 100),
                borderRadius: 90,
                border: "4px solid #ffc266",
                opacity: 1 - a,
                transform: `scale(${2 * rise(a, 1)})`,
              }}
            />
          )}
          <svg width="44" height="56" viewBox="0 0 44 56">
            <path
              d="M3 3L39 32L24 33L33 49L24 53L16 36L3 46Z"
              fill="#fffaf0"
              stroke="#1d110c"
              strokeWidth="3"
              strokeLinejoin="round"
            />
          </svg>
        </div>
      )}
    </div>
  );
}

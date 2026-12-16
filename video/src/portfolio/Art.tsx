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
export type Source = { real: boolean; native: boolean; pictures?: Record<string, string> };
export const PrivateFrames = React.createContext<Record<string, string> | undefined>(undefined);

function usePicture(name: string) {
  const pictures = React.useContext(PrivateFrames);
  if (pictures && !pictures[name]) throw Error("Missing private capture: " + name);
  return pictures ? pictures[name] : staticFile(name + ".png");
}

export function Brand({
  x,
  y,
  size = 40,
  dark = false,
  url = false,
}: {
  x: number;
  y: number;
  size?: number;
  dark?: boolean;
  url?: boolean;
}) {
  return (
    <div
      style={{
        ...at(x, y),
        display: "flex",
        alignItems: "center",
        gap: size * 0.32,
        color: dark ? ink : ivory,
        fontFamily: serif,
        fontWeight: 650,
        fontSize: size,
        letterSpacing: "-.045em",
      }}
    >
      <Img src={staticFile("mark.svg")} style={{ width: size * 1.06 }} />
      {url ? "longhouse.ai" : "Longhouse"}
    </div>
  );
}

// One closed five-second cycle. Each line is a travelling contour, so the
// shape and its velocity agree on either side of a banner loop.
export function Field({ t, light = false, center = 0.78 }: { t: number; light?: boolean; center?: number }) {
  const p = (t * 2 * Math.PI) / 5;
  return (
    <AbsoluteFill
      style={{
        background: light
          ? paper
          : `radial-gradient(ellipse 60% 76% at ${center * 100}% 59%, #a33914, #401608 46%, transparent 88%),#100c0c`,
      }}
    >
      <svg width="100%" height="100%" viewBox="0 0 1600 900" preserveAspectRatio="none">
        {Array.from({ length: 32 }, (_, i) => {
          const v = i / 32;
          const wave = Math.sin(p + v * 3);
          const d = `M -80 ${840 - 215 * v + 42 * wave} C 420 ${670 + 380 * v}, 682 ${1000 - 315 * v + 55 * wave}, 960 ${530 + 250 * v} S 1340 ${80 + 420 * v + 80 * wave}, 1680 ${50 + 596 * v}`;
          return (
            <path
              key={i}
              d={d}
              fill="none"
              stroke={light ? "#aa481e" : i % 4 === 0 ? "#ffcf79" : "#ff6927"}
              strokeOpacity={(light ? 0.16 : 0.38) * (0.66 + 0.33 * Math.sin(p + i * 0.34))}
              strokeWidth={i % 4 === 0 ? 1.7 : 1.15}
            />
          );
        })}
      </svg>
      {Array.from({ length: 30 }, (_, i) => {
        const k = (t / 5 + 0.618 * i) % 1;
        return (
          <div
            key={i}
            style={{
              position: "absolute",
              left: 6 + ((i * 53) % 84) + 5 * k + "%",
              top: 100 * (1 - k) + "%",
              width: 2 + (i % 4),
              height: 2 + (i % 4),
              borderRadius: "50%",
              background: light ? "#c45824" : gold,
              opacity: Math.sin(k * Math.PI) ** 2 * 0.7,
            }}
          />
        );
      })}
    </AbsoluteFill>
  );
}

export function Words({
  x,
  y,
  lines,
  size,
  t = 1,
  dark = false,
}: {
  x: number;
  y: number;
  lines: string[];
  size: number;
  t?: number;
  dark?: boolean;
}) {
  return (
    <div
      style={{
        ...at(x, y),
        fontSize: size,
        whiteSpace: "nowrap",
        lineHeight: 1.06,
        letterSpacing: "-.064em",
        fontWeight: 650,
        color: dark ? ink : ivory,
      }}
    >
      {lines.map((line, i) => {
        const accent = line.startsWith("*");
        const enter = rise(t - i * 0.085, 0.52);
        return (
          <div key={i} style={{ overflow: "hidden", paddingBottom: ".1em", marginBottom: "-.1em" }}>
            <div
              style={{
                transform: `translateY(${110 * (1 - enter)}%)`,
                paddingRight: ".1em",
                fontFamily: accent ? serif : "Inter",
                wordSpacing: accent ? ".09em" : ".04em",
                letterSpacing: accent ? "-.034em" : "-.052em",
                fontWeight: accent ? 550 : 670,
                color: accent ? (dark ? "#aa3d10" : gold) : undefined,
              }}
            >
              {accent ? line.slice(1) : line}
            </div>
          </div>
        );
      })}
    </div>
  );
}

export function Label({
  x,
  y,
  text,
  dark = false,
  size = 25,
}: {
  x: number;
  y: number;
  text: string;
  dark?: boolean;
  size?: number;
}) {
  return (
    <div
      style={{
        ...at(x, y),
        color: dark ? "#8d3716" : gold,
        fontFamily: mono,
        letterSpacing: ".095em",
        fontSize: size,
        whiteSpace: "nowrap",
        textTransform: "uppercase",
      }}
    >
      {text}
    </div>
  );
}

export function CabinArt({ x, y, w, t }: { x: number; y: number; w: number; t: number }) {
  return (
    <div style={{ ...at(x, y, w, w * 0.4), mixBlendMode: "multiply" }}>
      <Img src={staticFile("cabin.webp")} style={{ width: w }} />
      {[1, 2, 3].map((i) => (
        <div
          key={i}
          style={{
            ...at(w * 0.13, w * 0.165),
            width: w * 0.036,
            height: w * 0.036,
            borderRadius: "50%",
            border: `2px solid #eb7a23`,
            transform: `translate(-50%,-50%) scale(${1 + i * 0.4 + 0.16 * Math.sin((t * 2 * Math.PI) / 5)})`,
            opacity: 0.62 - i * 0.14,
          }}
        />
      ))}
    </div>
  );
}

const terminal = {
  ...claudeHandoff,
  rowPool: claudeHandoff.rowPool.map((row) =>
    row.map((run) => ({
      ...run,
      text: run.text.replaceAll("\u2014", "-").replaceAll("/tmp/demo-repo", "~/ws/demo-repo"),
    })),
  ),
};

export function Terminal({ time, x, y, w, angle = 0 }: { time: number; x: number; y: number; w: number; angle?: number }) {
  return (
    <div
      style={{
        ...at(x, y, 1200, 623),
        transformOrigin: "top left",
        transform: `rotate(${angle}deg) scale(${w / 1200})`,
        padding: "0 40px",
        borderRadius: 32,
        border: "2px solid #927366",
        background: "#141112",
        boxShadow: "0 38px 90px #0008",
      }}
    >
      <div
        style={{
          height: 74,
          display: "flex",
          alignItems: "center",
          gap: 12,
          borderBottom: "1px solid #fff2",
          marginBottom: 20,
        }}
      >
        {[fire, gold, "#70c79a"].map((c) => (
          <div key={c} style={{ background: c, width: 16, height: 16, borderRadius: 16 }} />
        ))}
        <span style={{ font: "23px Jet", color: ivory, marginLeft: 22 }}>Claude Code · demo-repo</span>
      </div>
      <TerminalGrid timeline={terminal} tSec={time} cellW={17.4} cellH={35} fontFamily={mono} />
    </div>
  );
}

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
  const h = w * (source.native ? 2622 / 1206 : 660 / 402);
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
        boxShadow: `0 0 0 ${w * 0.013}px #070707,0 0 0 ${w * 0.017}px #887461,0 0 0 ${w * 0.02}px #28231f,0 38px 108px #1a090875`,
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
            ...at(w * 0.88, h * 0.911, w * 0.16, w * 0.16),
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
  pointer,
  click = -1,
}: {
  name: string;
  x: number;
  y: number;
  w: number;
  pointer?: number[];
  click?: number;
}) {
  const a = unit(click / 0.4);
  return (
    <div
      style={{
        ...at(x, y, w, (w * 9) / 16),
        borderRadius: w * 0.019,
        overflow: "hidden",
        boxShadow: "0 24px 95px #130400a0, 0 0 0 2px #ffce9477",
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

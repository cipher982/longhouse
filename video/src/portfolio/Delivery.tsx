import React from "react";
import { AbsoluteFill, useCurrentFrame } from "remotion";
import {
  at,
  blue,
  Brand,
  glide,
  grid,
  ink,
  ivory,
  mono,
  ochre,
  paper,
  Phone,
  phoneHeight,
  phoneSend,
  rise,
  sage,
  Terminal,
  Text,
  Web,
  type Source,
} from "./Art";
import { edits, fps } from "./edits";
import { flightFrames, promptCell, transferAt, transfers, type Transfer } from "./transfer";

type Point = { x: number; y: number };
const cell = promptCell();

function Message({
  from,
  terminal,
  id,
  elapsed,
}: {
  from: Point;
  terminal: Point & { w: number };
  id: Transfer;
  elapsed: number;
}) {
  const { width, height } = edits[id];
  const age = elapsed - flightFrames;
  const read = transfers[id].read;
  if (elapsed < 0 || age >= read) return null;
  const k = terminal.w / grid.width;
  const row = terminal.y + (grid.border + grid.title + grid.gap + (cell.row + 0.5) * grid.cellH) * k;
  const col = (n: number) => terminal.x + (grid.border + grid.inset + grid.cellW * n) * k;
  const left = col(cell.column) - 10;
  const end = { x: col(cell.end) + 15, y: row };
  // A sideways bow on the stacked cuts keeps the tip on screen. Cut
  // the curve at the moving tip so the tail follows the same path.
  const control =
    width <= height ? { x: 1170, y: (from.y + row) / 2 } : id === "WebRelay" ? { x: 1210, y: 325 } : { x: 1060, y: 500 };
  const u = Math.min(1, elapsed / flightFrames);
  const p = 0.48 * u + 0.52 * glide(u, 1);
  const mix = (a: Point, b: Point) => ({ x: a.x + p * (b.x - a.x), y: a.y + p * (b.y - a.y) });
  const q = mix(from, control);
  const tangent = mix(control, end);
  const tip = mix(q, tangent);
  const angle = (Math.atan2(tangent.y - q.y, tangent.x - q.x) * 180) / Math.PI;
  const path = `M${from.x} ${from.y} Q${q.x} ${q.y} ${tip.x} ${tip.y}`;
  const fade = 1 - glide(age, 11);
  return (
    <svg width={width} height={height} style={at(0, 0)}>
      {age >= 0 && (
        <g opacity={1 - glide(age - read + 7, 7)}>
          <rect
            x={left}
            y={row - 22}
            width={end.x - left}
            height={44}
            rx={9}
            fill={ochre}
            fillOpacity={0.16}
            stroke={ochre}
            strokeWidth={4}
          />
          <circle
            cx={end.x}
            cy={row}
            r={12 + 55 * rise(age, 14)}
            fill="none"
            stroke={ochre}
            strokeWidth={6}
            opacity={1 - glide(age, 14)}
          />
        </g>
      )}
      <g opacity={fade}>
        <path d={path} fill="none" stroke={ink} strokeWidth={13} strokeLinecap="round" />
        <path d={path} fill="none" stroke={ochre} strokeWidth={7} strokeLinecap="round" />
        <circle cx={from.x} cy={from.y} r={12} stroke={ink} strokeWidth={4} fill={ochre} />
        <g
          transform={`translate(${tip.x} ${tip.y}) rotate(${angle}) scale(${(0.56 + 0.44 * rise(elapsed, 6)) * (1 - 0.6 * glide(age, 10))})`}
          strokeLinejoin="round"
        >
          <path d="M0 0L-85 -37L-62 0L-85 37Z" stroke={ivory} strokeWidth={12} />
          <path d="M0 0L-85 -37L-62 0L-85 37Z" fill={ochre} stroke={ink} strokeWidth={6} />
          <path d="M-62 0H-6" stroke={ink} strokeWidth={5} />
        </g>
      </g>
    </svg>
  );
}

export function Delivery({ id, source }: { id: Transfer; source: Source }) {
  const frame = useCurrentFrame();
  const { elapsed, landed, time, result: finished } = transferAt(id, frame);
  const web = id === "WebRelay";
  const square = id === "Desk";
  const tall = id === "Signal";
  // Signal cuts to a full-screen reply. Keep this shot on the send
  // until the wipe instead of flashing the next caption for one frame.
  const result = finished && !tall;
  const stacked = square || tall;
  const terminal = square ? { x: 70, y: 107, w: 940 } : tall ? { x: 48, y: 285, w: 984 } : { x: 60, y: 395, w: 1046 };
  const phoneW = tall ? 824 : square ? 635 : 675;
  const phoneX = stacked ? (1080 - phoneW) / 2 : 1207;
  const bottom = tall ? 1756 : square ? 1020 : 994;
  const h = phoneHeight(source, phoneW);
  const browser = { x: 1160, y: 190, w: 714, h: 806.4 };
  const send = source.send;
  if (web && !send) throw Error("Missing Web Send coordinates");
  const from =
    web && send
      ? { x: browser.x + send.x * browser.w, y: browser.y + send.y * browser.h }
      : source.native
        ? { x: phoneX + phoneSend.x * phoneW, y: bottom - (1 - phoneSend.y) * h + phoneSend.offset * phoneW }
        : { x: phoneX + (stacked ? 0.95 : 0.16) * phoneW, y: bottom - 0.089 * h };
  const n = elapsed < 0 ? 3 : result ? 5 : 4;
  const title =
    landed < 0
      ? web
        ? "Click Send in Longhouse."
        : source.native
          ? "Tap Send on your iPhone."
          : "Send a message from your iPhone."
      : result
        ? web
          ? "The reply appears in your browser."
          : "The reply appears on your iPhone."
        : tall || landed < transfers[id].read + 14
          ? "Your message reaches the terminal."
          : "Claude runs the tests on your Mac.";
  const move = glide(elapsed + 38, 34);
  return (
    <AbsoluteFill style={{ background: paper }}>
      {web ? (
        <>
          <div style={{ ...at(1130, 0, 790, 1080), background: blue }} />
          <Text x={1160} y={49} size={32} w={740} font={mono}>
            Longhouse on the web
          </Text>
          <div
            style={{
              ...at(browser.x, browser.y - 57, browser.w, 76),
              borderRadius: 16,
              background: ink,
              color: ivory,
              textAlign: "center",
              font: "24px/57px Jet",
            }}
          >
            longhouse.ai
          </div>
          <Web
            name={n === 3 ? "compose" : n === 4 ? "sent" : "reply"}
            {...browser}
            pointer={
              elapsed < 0 && send
                ? [send.x * move + 0.51 * (1 - move), ((send.y * move + 0.71 * (1 - move)) * browser.h) / browser.w]
                : undefined
            }
          />
        </>
      ) : (
        <>
          <div
            style={{
              ...at(stacked ? 0 : 1170, 0, stacked ? 1080 : 750, edits[id].height),
              background: square ? blue : sage,
            }}
          />
          <Phone source={source} light x={phoneX} y={bottom - h} w={phoneW} n={n} tap={elapsed / fps + 0.18} />
          {tall && <div style={{ ...at(0, 880, 1080, 104), background: sage }} />}
          {stacked ? (
            <div style={{ ...at(0, 0, 1080, tall ? 880 : 622), background: paper }} />
          ) : (
            <div style={{ ...at(1170, 0, 750, 145), background: sage }} />
          )}
          {!square && (
            <Text x={tall ? 54 : 1236} y={tall ? 905 : 72} size={32} w={670} font={mono}>
              Longhouse on iPhone
            </Text>
          )}
        </>
      )}
      {stacked ? (
        <Brand x={square ? 790 : 620} y={square ? 30 : 903} size={square ? 32 : 37} />
      ) : (
        <Brand x={60} y={54} size={46} />
      )}
      <Text
        x={terminal.x}
        y={square ? 29 : tall ? 102 : 177}
        size={square ? 38 : tall ? 47 : 51}
        w={square ? 715 : tall ? 990 : 1070}
      >
        {title}
      </Text>
      {!square && (
        <Text x={terminal.x} y={terminal.y - 63} size={32} w={920} font={mono}>
          Claude Code on Mac
        </Text>
      )}
      <Terminal {...terminal} time={time} />
      <Message id={id} elapsed={elapsed} from={from} terminal={terminal} />
    </AbsoluteFill>
  );
}

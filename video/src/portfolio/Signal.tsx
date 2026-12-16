import React from "react";
import { AbsoluteFill, Img, staticFile } from "remotion";
import { HANDOFF } from "../demo/story";
import {
  at,
  Brand,
  CabinArt,
  blue,
  glide,
  ink,
  mono,
  ochre,
  paper,
  Phone,
  phoneHeight,
  rise,
  sage,
  serif,
  Terminal,
  Text,
  Web,
  type Source,
} from "./Art";

// The edits follow the recorded prompt and its destination.
export function Signal({ t, source }: { t: number; source: Source }) {
  const beat = Math.floor(t / 2);
  const p = t % 2;
  if (beat === 5)
    return (
      <AbsoluteFill style={{ background: ochre }}>
        <Img
          src={staticFile("mark.svg")}
          style={{ ...at(316, 470, 448), transform: "scale(" + (0.8 + 0.2 * rise(p)) + ")" }}
        />
        <div
          style={{
            ...at(0, 1020, 1080),
            textAlign: "center",
            fontFamily: serif,
            fontWeight: 630,
            fontSize: 138,
            letterSpacing: "-.02em",
            color: ink,
          }}
        >
          longhouse.ai
        </div>
      </AbsoluteFill>
    );
  if (beat === 0 || beat === 3) {
    const start = beat === 0;
    const command = source.real ? "Session replay" : start ? "$ longhouse claude" : "test_inventory.py";
    const prefix = start && !source.real ? 6 : command.length;
    return (
      <AbsoluteFill style={{ background: ochre }}>
        <Brand x={71} y={130} size={55} />
        <Text x={60} y={454} size={83} w={988} font={mono}>
          {command.slice(0, prefix + Math.floor(p * 12)) + (start && !source.real && p < 1.15 ? "▏" : "")}
        </Text>
        {source.real ? (
          <Web name={start ? "request" : "detail"} x={55} y={725} w={970} />
        ) : (
          <Terminal
            x={47}
            y={697 + 105 * (1 - rise(p, 0.6))}
            w={993}
            time={
              start
                ? HANDOFF.holdSec
                : HANDOFF.replayStartSec + glide(p, 1.16) * (HANDOFF.replayEndSec - HANDOFF.replayStartSec)
            }
          />
        )}
      </AbsoluteFill>
    );
  }
  const w = 944;
  const zoom = beat === 2 ? glide(p, 0.52) - glide(p - 1.3, 0.68) : 0;
  const n = beat === 4 ? 5 : t < 5 ? 3 : 4;
  return (
    <AbsoluteFill style={{ background: ink }}>
      <div style={{ ...at(0, 0, 1080, 1920), transformOrigin: "50% 80%", transform: "scale(" + (1 + 0.118 * zoom) + ")" }}>
        <Phone source={source} light x={68} y={1660 - phoneHeight(source, w)} w={w} n={n} tap={t - 4.81} />
      </div>
      <div style={{ ...at(0, 0, 1080, 315), background: ink }}>
        <div style={{ ...at(70, 147), color: ochre, fontFamily: mono, fontSize: 46 }}>Longhouse for iOS</div>
      </div>
    </AbsoluteFill>
  );
}

export const cards = ["Takeaway", "Index", "InFlight", "Source"] as const;
export function Card({ id, source }: { id: (typeof cards)[number]; source: Source }) {
  if (id === "Source")
    return (
      <AbsoluteFill style={{ background: paper }}>
        <Text x={54} y={69} w={1000} size={222} font={serif} weight={520}>
          Longhouse
        </Text>
        <CabinArt x={-568} y={335} w={1925} />
        <div style={{ ...at(60, 1180, 960, 2), background: ink }} />
        <Text x={62} y={1227} w={660} size={34}>
          Session history for coding agents
        </Text>
        <Text x={780} y={1225} w={272} size={33} font={mono}>
          longhouse.ai
        </Text>
      </AbsoluteFill>
    );
  if (id === "Index")
    return (
      <AbsoluteFill style={{ background: blue }}>
        <Brand x={67} y={71} size={54} />
        <Text x={57} y={224} w={957} size={85} weight={560}>
          {source.real ? "A conversation from the session archive" : "Find the conversation about a failing test"}
        </Text>
        <Web x={61} y={606} w={source.real ? 959 : 1580} name={source.real ? "detail" : "search"} />
      </AbsoluteFill>
    );
  if (id === "Takeaway")
    return (
      <AbsoluteFill style={{ background: "#e9ac8d" }}>
        <Phone x={138} y={1260 - phoneHeight(source, 804)} w={804} n={5} checkout source={source} light />
        <div style={{ ...at(0, 0, 1080, 277), background: "#e9ac8d" }}>
          <Brand x={75} y={75} size={60} />
          <Text x={76} y={166} w={971} size={44}>
            {source.real ? "A saved conversation on iOS" : "A checkout test running on a Mac"}
          </Text>
        </div>
      </AbsoluteFill>
    );
  return (
    <AbsoluteFill style={{ background: sage }}>
      <Brand x={71} y={62} size={51} />
      <Text x={66} y={164} w={952} size={73} font={serif}>
        {source.real ? "Reading saved sessions on iOS" : "Message Claude Code from your phone"}
      </Text>
      <div style={{ ...at(0, 384, 1080, 966), overflow: "hidden" }}>
        <Phone source={source} x={178} y={906 - phoneHeight(source, 724)} w={724} n={4} />
      </div>
    </AbsoluteFill>
  );
}

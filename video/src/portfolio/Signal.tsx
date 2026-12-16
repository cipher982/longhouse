import React from "react";
import { AbsoluteFill } from "remotion";
import {
  at,
  Brand,
  CabinArt,
  Field,
  fire,
  gold,
  glide,
  ink,
  ivory,
  Label,
  mono,
  paper,
  Phone,
  rise,
  serif,
  Terminal,
  Web,
  Words,
  type Source,
} from "./Art";
import { HERO_SESSIONS } from "../demo/story";

// A fast portrait spot. The moving bands meet on the downbeat. All type,
// including the big outlined repeats, is live and follows the same clock.
export function Signal({ t, source }: { t: number; source: Source }) {
  const p = t % 2;
  if (t >= 10)
    return (
      <AbsoluteFill style={{ background: fire, color: ink }}>
        {Array.from({ length: 9 }, (_, i) => (
          <div
            key={i}
            style={{
              ...at(540, 50 + i * 200),
              fontFamily: serif,
              fontSize: 145,
              letterSpacing: "-.058em",
              fontWeight: 650,
              lineHeight: 1,
              whiteSpace: "nowrap",
              transform: `translateX(-50%) translateX(${(i % 2 ? -1 : 1) * (1 - rise(p, 0.5 + i * 0.05)) * 1200}px)`,
              WebkitTextStroke: "2px " + ink,
              color: i === 4 ? ink : "transparent",
              opacity: 1 - 0.19 * Math.abs(i - 4),
            }}
          >
            longhouse.ai
          </div>
        ))}
      </AbsoluteFill>
    );
  const intro = t < 2,
    mac = t >= 2 && t < 4,
    phone = t >= 6 && t < 10;
  if (intro || (!mac && !phone)) {
    const text = intro ? ["LEFT", "YOUR", "DESK?"] : ["ONE", "MORE", "THING."];
    return (
      <AbsoluteFill style={{ background: intro ? ink : fire, color: intro ? ivory : ink }}>
        <Brand x={75} y={153} size={56} dark={!intro} />
        <div style={{ ...at(-500, 338, 2080, 1160), transform: `rotate(-6deg) scale(${0.96 + 0.07 * glide(p, 2)})` }}>
          {text.map((word, i) => (
            <div
              key={word}
              style={{
                ...at(0, 70 + i * 313, 2080),
                fontSize: i === 2 && !intro ? 259 : 280,
                fontWeight: 900,
                letterSpacing: "-.05em",
                lineHeight: 1,
                textAlign: "center",
                color: i === 2 ? (intro ? fire : ivory) : undefined,
                transform: `translateX(${(i === 1 ? -1 : 1) * 1550 * (1 - rise(p + 0.3 - i * 0.25, 0.56))}px)`,
              }}
            >
              {word}
            </div>
          ))}
        </div>
        <div
          style={{
            ...at(-120, 1505, 1280, 90),
            background: intro ? fire : ink,
            transform: "rotate(-6deg)",
            overflow: "hidden",
          }}
        >
          <div
            style={{
              ...at(-320 * p, 15),
              whiteSpace: "nowrap",
              font: `47px ${mono}`,
              fontWeight: 500,
              color: intro ? ink : ivory,
            }}
          >
            {(intro ? " LONGHOUSE   /   WEB   +   iOS   /  " : " TERMINAL   →   PHONE   →  ").repeat(5)}
          </div>
        </div>
      </AbsoluteFill>
    );
  }
  const result = t >= 8;
  const zoom = rise(p, 0.52);
  const w = 972 - 96 * zoom;
  const top = source.native ? 2.174 : 1.642;
  const lead = source.real
    ? mac
      ? "On the web."
      : result
        ? "The reply."
        : "On iOS."
    : mac
      ? "On your Mac."
      : result
        ? "Four passed."
        : "One more test.";
  const beat = HERO_SESSIONS[0].window;
  return (
    <AbsoluteFill style={{ background: ink }}>
      <Field t={t * 2.5} center={0.38} />
      <Brand x={63} y={145} size={51} url />
      <Words x={52} y={284} size={126} t={p + 0.29} lines={[lead]} />
      {mac ? (
        <div style={{ ...at(0, 552, 1080, 780), transform: `scale(${1.35 - 0.35 * zoom}) rotate(${-4 + 2 * p}deg)` }}>
          {source.real ? (
            <Web x={35} y={12} w={1010} name="request" />
          ) : (
            <Terminal x={27} y={43} w={1035} time={beat.startSec + (beat.endSec - beat.startSec) * glide(p, 1.5)} />
          )}
        </div>
      ) : (
        <div
          style={{
            ...at(0, 470, 1080, 1210),
            overflow: "hidden",
            maskImage: "linear-gradient(transparent,black 10%,black 91%,transparent)",
          }}
        >
          <Phone
            source={source}
            x={(1080 - w) / 2}
            y={563 - top * w * 0.66 + 80 * (1 - zoom)}
            w={w}
            n={result ? 5 : t < 7.54 ? 3 : 4}
            light
            angle={(1 - zoom) * -6}
            tap={t - 7.36}
          />
        </div>
      )}
      {mac && (
        <div style={{ ...at(65, 1320), fontSize: 52, fontFamily: mono, color: gold }}>
          {source.real ? "Session replay" : "$ longhouse claude"}
        </div>
      )}
    </AbsoluteFill>
  );
}

export const cards = ["Takeaway", "Index", "InFlight", "Source"] as const;
export function Card({ id, source }: { id: (typeof cards)[number]; source: Source }) {
  if (id === "Source")
    return (
      <AbsoluteFill style={{ background: paper }}>
        <Brand x={73} y={74} size={48} dark url />
        <Words x={66} y={238} size={105} dark lines={["Your agents", "run on your", "*own machines."]} />
        <CabinArt x={-115} y={608} w={1340} t={1} />
        <div style={{ ...at(72, 1200, 920), fontSize: 39, letterSpacing: "-.035em", color: ink }}>
          Try the hosted alpha or self-host.
        </div>
      </AbsoluteFill>
    );
  if (id === "Index")
    return (
      <AbsoluteFill style={{ background: ink }}>
        <Field t={1.25} />
        <Brand x={70} y={70} size={48} url />
        <Words
          x={65}
          y={196}
          size={101}
          lines={source.real ? ["Your session", "*on the web."] : ["Who fixed that", "*flaky test?"]}
        />
        <div style={{ ...at(72, 493, 900), color: ivory, fontSize: 44, letterSpacing: "-.04em", lineHeight: 1.19 }}>
          {source.real ? "Read the original exchange." : "Search your Claude Code and Codex sessions together."}
        </div>
        <Web x={69} y={660} w={source.real ? 955 : 1570} name={source.real ? "detail" : "search"} />
      </AbsoluteFill>
    );
  if (id === "Takeaway")
    return (
      <AbsoluteFill style={{ background: fire, color: ink }}>
        <Brand x={64} y={63} size={50} dark url />
        <div
          style={{
            ...at(57, 205),
            fontSize: 165,
            fontWeight: 880,
            wordSpacing: ".12em",
            letterSpacing: "-.045em",
            lineHeight: 0.89,
          }}
        >
          OUT OF
          <br />
          OFFICE.
        </div>
        <div style={{ ...at(66, 562), fontFamily: serif, fontSize: 71, letterSpacing: "-.045em", color: ink }}>
          Still in the session.
        </div>
        <div
          style={{
            ...at(120, 715, 900, 860),
            overflow: "hidden",
            transform: "rotate(-5deg)",
            borderRadius: 78,
            boxShadow: "0 40px 56px #45150988",
          }}
        >
          <Phone x={0} y={source.native ? -950 : -560} w={900} n={5} checkout source={source} light />
        </div>
      </AbsoluteFill>
    );
  return (
    <AbsoluteFill style={{ background: ink, color: ivory }}>
      <Field t={4.2} />
      <Brand x={67} y={60} size={50} url />
      <Words
        x={62}
        y={209}
        size={103}
        lines={source.real ? ["Pick up the", "*same thread."] : ["One more test", "*before dinner."]}
      />
      <Label x={72} y={524} text="Longhouse for iOS" size={31} />
      <div style={{ ...at(0, 626, 1080, 740), overflow: "hidden", maskImage: "linear-gradient(transparent,black 14%)" }}>
        <Phone source={source} x={88} y={source.native ? -905 : -380} w={904} n={4} />
      </div>
    </AbsoluteFill>
  );
}

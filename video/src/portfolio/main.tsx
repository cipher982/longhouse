import React, { useEffect, useState } from "react";
import {
  AbsoluteFill,
  Audio,
  Composition,
  cancelRender,
  continueRender,
  delayRender,
  registerRoot,
  staticFile,
  useCurrentFrame,
  useVideoConfig,
} from "remotion";
import { Card, Signal, cards } from "./Signal";
import { HERO_SESSIONS, HANDOFF } from "../demo/story";
import {
  at,
  PrivateFrames,
  Brand,
  CabinArt,
  Field,
  fire,
  glide,
  gold,
  ink,
  ivory,
  Label,
  mono,
  paper,
  Phone,
  rise,
  serif,
  Terminal,
  unit,
  Web,
  Words,
  type Source,
} from "./Art";
import { edits, fps, isBanner, type Edit } from "./edits";

function Fonts() {
  const [handle] = useState(() => delayRender("Load the brand fonts"));
  useEffect(() => {
    const faces = [
      ["Fraunces", "fraunces-latin", "100 900"],
      ["Inter", "inter-latin", "100 900"],
      ["Jet", "jetbrains-mono-regular", "400"],
    ];
    Promise.all(
      faces.map(async ([family, name, weight]) => {
        const face = await new FontFace(family, "url(" + staticFile(name + ".woff2") + ")", { weight }).load();
        document.fonts.add(face);
      }),
    )
      .then(() => continueRender(handle))
      .catch(cancelRender);
  }, [handle]);
  return null;
}

const h = (source: Source, w: number) => w * (source.native ? 2622 / 1206 : 660 / 402);
const handoff = (t: number) => HANDOFF.replayStartSec + unit(t) * (HANDOFF.replayEndSec - HANDOFF.replayStartSec);
const first = (t: number) =>
  HERO_SESSIONS[0].window.startSec + unit(t) * (HANDOFF.holdSec - HERO_SESSIONS[0].window.startSec);

function Banner({ t, id, source }: Scene) {
  const phase = (t * 2 * Math.PI) / 5;
  const light = id === "Cabin";
  const n = t < 1.55 || t >= 4.65 ? 3 : t < 3 ? 4 : 5;
  const scroll = glide(t - 1, 1.5) - glide(t - 3.4, 1.5);
  if (light)
    return (
      <AbsoluteFill style={{ background: paper }}>
        <CabinArt x={590 - 12 * Math.sin(phase)} y={81} w={960 + 15 * Math.sin(phase)} t={t} />
        <Brand x={58} y={47} size={40} dark url />
        <Words x={52} y={143} size={76} dark lines={["Find that one", "*coding session."]} />
        <div style={{ ...at(61, 365), fontSize: 30, color: ink }}>Search across agents and machines.</div>
      </AbsoluteFill>
    );
  const w = 492 + 12 * scroll;
  return (
    <AbsoluteFill>
      <Field t={t} />
      <Brand x={64} y={48} size={40} url />
      <Words
        x={60}
        y={144}
        size={76}
        lines={source.real ? ["Your session", "*on your phone."] : ["Steer Claude Code", "*from your phone."]}
      />
      <Label x={66} y={395} text="Longhouse  /  iOS" size={23} />
      <Phone
        x={875 + 9 * Math.sin(phase)}
        y={494 - h(source, w) * 0.804 + 5 * Math.cos(phase)}
        w={w}
        n={n}
        light
        source={source}
        angle={-4 + 1.5 * Math.sin(phase)}
      />
    </AbsoluteFill>
  );
}

function End({ t, w, height, source }: Scene) {
  const small = w === 1080;
  const tall = height > w;
  const y = tall ? 525 : small ? 210 : 172;
  const size = small ? 124 : 200;
  return (
    <AbsoluteFill style={{ background: paper, color: ink, textAlign: "center" }}>
      <div style={{ ...at(0, y - 100, w), fontSize: small ? 32 : 44, letterSpacing: "-.03em", fontWeight: 510 }}>
        {source.real ? "Follow a coding session across screens." : "Try the free alpha or self-host."}
      </div>
      <div
        style={{
          ...at(0, y, w),
          fontFamily: serif,
          fontSize: size,
          letterSpacing: "-.05em",
          lineHeight: 1.1,
          fontWeight: 600,
          transform: `scale(${0.94 + 0.06 * rise(t)})`,
        }}
      >
        longhouse<span style={{ color: "#ab4011" }}>.ai</span>
      </div>
      <CabinArt x={small ? -165 : 90} y={tall ? 765 : small ? 444 : 438} w={small ? 1410 : 1740} t={t} />
    </AbsoluteFill>
  );
}

type Scene = { source: Source; id: Edit; t: number; w: number; height: number };
function Find({ t, source }: Scene) {
  const zoom = glide(t - 4.6, 1.2);
  const width = 1660 + 48 * zoom;
  const webName = source.real ? (t < 3 ? "request" : "detail") : t < 2 ? "timeline" : t < 4.5 ? "hits" : "search";
  const move = glide(t - 2.6, 1.38);
  const x = 0.065 + move * 0.88;
  return (
    <AbsoluteFill>
      <Field t={t} />
      <Brand x={119} y={60} size={42} url />
      <Words
        x={115}
        y={145}
        size={82}
        t={t + 0.35}
        lines={[
          source.real
            ? "Read the saved exchange."
            : t < 4.5
              ? "Search for a word you remember."
              : "Preview the matching message.",
        ]}
      />
      <Web
        name={webName}
        w={width}
        x={127 - 24 * zoom}
        y={309 - 40 * zoom + 65 * (1 - rise(t))}
        pointer={source.real ? undefined : [x, 0.092 + move * 0.086]}
        click={t - (t < 3 ? 2 : 4.5)}
      />
      {!source.real && zoom > 0 && (
        <div
          style={{
            // Start at the row's original pixels (1660 / 2490) so the
            // letters grow in place with no overlapping copy underneath.
            ...at(152.33 - 34.33 * zoom, 629 - 33 * zoom, 1684, 254),
            transformOrigin: "top left",
            overflow: "hidden",
            borderRadius: 29,
            boxShadow: "0 18px 60px #000c,0 0 0 2px #f7bc67",
            transform: `scale(${(2 + zoom) / 3})`,
          }}
        >
          <Web name="search" x={-38} y={-480} w={2490} />
        </div>
      )}
      {!source.real && t >= 1.25 && t < 2 && (
        <div
          style={{ ...at(168, 431), background: "#0c0906", color: ivory, fontSize: 24, width: 520, height: 47, padding: 8 }}
        >
          {"flaky".slice(0, Math.floor((t - 1.25) * 8))}│
        </div>
      )}
    </AbsoluteFill>
  );
}

function Opener({ t, source }: Scene) {
  const slide = rise(t + 0.35, 1);
  return (
    <AbsoluteFill style={{ background: paper }}>
      <CabinArt x={70 - 40 * glide(t, 4)} y={411} w={1750 + 75 * glide(t, 4)} t={t} />
      <Brand x={110} y={65} size={46} dark />
      <Words
        x={103}
        y={170}
        size={122}
        dark
        t={t + 0.5}
        lines={source.real ? ["A coding session", "*on two screens."] : ["You left your desk.", "*Claude is still coding."]}
      />
      <Phone x={1318 + 230 * (1 - slide)} y={78 - 12 * t} w={450} n={3} source={source} angle={8 - 3 * slide} />
    </AbsoluteFill>
  );
}

function Walk(scene: Scene) {
  const { t, source } = scene;
  if (t < 4) return <Opener {...scene} />;
  if (t >= 42) return <End {...scene} t={t - 42} />;
  if (t >= 34) return <Find {...scene} t={t - 34} />;
  if (t < 9) {
    const z = glide(t - 4.5, 3);
    return (
      <AbsoluteFill>
        <Field t={t} />
        <Brand x={115} y={68} size={42} />
        <Label x={116} y={255} text={source.real ? "01  /  Web" : "01  /  Terminal"} />
        <Words
          x={111}
          y={317}
          size={77}
          t={t - 3.87}
          lines={source.real ? ["Open a saved", "*conversation."] : ["Start Claude", "Code with", "*Longhouse."]}
        />
        {!source.real && (
          <div style={{ ...at(118, 650), fontFamily: mono, fontSize: 41, color: ivory }}>
            <span style={{ color: fire }}>$ </span>
            {"longhouse claude".slice(0, Math.floor((t - 4) * 16))}
          </div>
        )}
        {source.real ? (
          <Web name="request" w={1120} x={714} y={212} />
        ) : (
          <Terminal x={725 - 32 * z} y={255 - 42 * z} w={1120 + 52 * z} time={first((t - 4.5) / 3.3)} />
        )}
      </AbsoluteFill>
    );
  }
  if (t < 14) {
    const z = glide(t - 9.6, 2.7);
    return (
      <AbsoluteFill>
        <Field t={t} />
        <Label x={105} y={65} text="02  /  Web" />
        <Words
          x={100}
          y={125}
          size={80}
          t={t - 9}
          lines={[source.real ? "See the reply in context." : "Check your agents in one timeline."]}
        />
        <Web
          name={source.real ? "detail" : "timeline"}
          x={100 - 46 * z}
          y={282 - 14 * z}
          w={1710 + 92 * z}
          pointer={source.real ? undefined : [0.47 - 0.28 * z, 0.29 - 0.115 * z]}
          click={t - 13.58}
        />
      </AbsoluteFill>
    );
  }
  if (t < 24 || t >= 30) {
    const result = t >= 30;
    const local = result ? t - 30 : t - 14;
    const zoom = result ? 1 : glide(local - 2.7, 1.65);
    const w = 426 + 350 * zoom + 10 * Math.sin(local * 1.1);
    const n = result ? 5 : t < 20 ? 3 : 4;
    const line = source.real
      ? result
        ? ["Pick up the", "*same thread."]
        : t < 18
          ? ["Open it", "*on iOS."]
          : ["Read the", "*reply."]
      : result
        ? ["All four", "*tests pass."]
        : t < 18
          ? ["Three tests", "*passed."]
          : ["What if the", "*shelf is empty?"];
    const help = source.real
      ? "Longhouse on iOS"
      : result
        ? "The result comes back to your phone."
        : t < 18
          ? "Check the fix on your phone."
          : "Send Claude a follow-up from iOS.";
    return (
      <AbsoluteFill>
        <Field t={t} light />
        <Brand x={111} y={75} size={46} dark />
        <Label x={115} y={304} text={result ? "05  /  Result" : "03  /  iOS"} dark />
        <Words x={105} y={367} size={107} t={t >= 18 && !result ? t - 18 : local} lines={line} dark />
        <div style={{ ...at(115, 670, 780), color: ink, fontSize: 45, letterSpacing: "-.035em" }}>{help}</div>
        <Phone
          x={1380 - w / 2}
          y={533 - h(source, w) * (0.5 + 0.164 * zoom)}
          w={w}
          n={n}
          angle={5 * (1 - zoom)}
          source={source}
          tap={t - 19.82}
        />
      </AbsoluteFill>
    );
  }
  const local = t - 24;
  const end = local >= 3.5 && !source.real;
  return (
    <AbsoluteFill>
      <Field t={t} />
      <Label x={105} y={58} text={end ? "04  /  Terminal" : "04  /  Web"} />
      <Words
        x={99}
        y={118}
        size={79}
        t={local}
        lines={[
          source.real
            ? "The same words on the web."
            : end
              ? "Claude runs the tests on your Mac."
              : "The follow-up lands in the same session.",
        ]}
      />
      {end ? (
        <Terminal x={225} y={247} w={1470} time={handoff((local - 3.5) / 2.2)} />
      ) : (
        <Web name="detail" x={111 - 65 * glide(local, 3)} y={275} w={1690 + 145 * glide(local, 3)} />
      )}
    </AbsoluteFill>
  );
}

function Desk(scene: Scene) {
  const { t, source } = scene;
  if (t >= 17) return <End {...scene} t={t - 17} />;
  const firstBeat = t < 4,
    terminal = t >= 4 && t < 8,
    follow = t >= 8 && t < 13;
  const local = t - (firstBeat ? 0 : terminal ? 4 : follow ? 8 : 13);
  const words = source.real
    ? firstBeat
      ? ["One session.", "*Two screens."]
      : terminal
        ? ["Read it", "*on the web."]
        : follow
          ? ["Open it", "*on iOS."]
          : ["There’s", "*the reply."]
    : firstBeat
      ? ["Away from", "*your desk?"]
      : terminal
        ? ["Claude fixed", "*the bug."]
        : follow
          ? ["Ask for", "*one more test."]
          : ["Four tests.", "*All passing."];
  const w = firstBeat ? 358 : 815 + 23 * glide(local, 4);
  const n = t < 10 ? 3 : follow ? 4 : 5;
  return (
    <AbsoluteFill>
      <Field t={t} light={firstBeat} />
      {firstBeat && <CabinArt x={-250} y={535} w={1350} t={t} />}
      <Brand x={65} y={53} size={40} dark={firstBeat} url />
      <Words x={56} y={153} size={firstBeat ? 124 : 102} t={local + (firstBeat ? 0.5 : 0)} dark={firstBeat} lines={words} />
      {terminal ? (
        source.real ? (
          <Web x={48} y={424} w={984} name="request" />
        ) : (
          <Terminal x={40} y={452} w={1000} time={first(local / 3)} />
        )
      ) : (
        <div
          style={{
            ...at(0, firstBeat ? 345 : 424, 1080, 720),
            overflow: "hidden",
            maskImage: firstBeat ? undefined : "linear-gradient(transparent,black 12%)",
          }}
        >
          <Phone
            source={source}
            x={firstBeat ? 641 - 13 * local : (1080 - w) / 2}
            y={firstBeat ? 100 - 9 * local : 422 - h(source, w) * 0.81}
            w={w}
            n={n}
            light
            angle={firstBeat ? 8 - 0.9 * local : 0}
            tap={t - 9.8}
          />
        </div>
      )}
    </AbsoluteFill>
  );
}

function Pocket(scene: Scene) {
  const { t, source } = scene;
  if (t >= 13) return <End {...scene} t={t - 13} />;
  const local = t < 4 ? t : t < 9 ? t - 4 : t - 9;
  const n = t < 5.5 ? 3 : t < 9 ? 4 : 5;
  const words = source.real
    ? t < 4
      ? ["Your session", "*on iOS."]
      : t < 9
        ? ["Read your", "*message."]
        : ["See the", "*reply."]
    : t < 4
      ? ["Flaky test", "*fixed?"]
      : t < 9
        ? ["Try it", "*100 times."]
        : ["100 runs.", "*No failures."];
  const z = glide(t - 2.8, 1.7);
  const w = 550 + 344 * z + 14 * Math.sin(t);
  return (
    <AbsoluteFill>
      <Field t={t} center={0.54} />
      <Brand x={85} y={142} size={49} url />
      <Words x={80} y={255} size={143} t={local + 0.24} lines={words} />
      <div style={{ ...at(0, 632, 1080, 1288), overflow: "hidden", maskImage: "linear-gradient(transparent,black 8%)" }}>
        <Phone
          source={source}
          x={(1080 - w) / 2}
          y={619 - h(source, w) * (0.5 + z * 0.125)}
          w={w}
          n={n}
          checkout
          light
          angle={(1 - z) * (-6 + 1.4 * t)}
          tap={t - 5.3}
        />
      </div>
    </AbsoluteFill>
  );
}

function Relay(scene: Scene) {
  const { t, source } = scene;
  if (t >= 8) return <End {...scene} t={t - 8} />;
  const start = t < 2,
    middle = t >= 2 && t < 6;
  const local = t - (start ? 0 : middle ? 2 : 6);
  const w = 716 + 22 * rise(local, 1.4);
  return (
    <AbsoluteFill style={{ background: ink }}>
      <Field t={t * 2} />
      <Brand x={95} y={67} size={48} url />
      {middle ? (
        <Words
          x={84}
          y={310}
          size={123}
          t={local}
          lines={source.real ? ["Back to", "*the thread."] : ["One more", "*test case."]}
        />
      ) : (
        <div
          style={{
            ...at(82, 100),
            fontSize: 620,
            fontWeight: 700,
            letterSpacing: "-.1em",
            color: ivory,
            transform: `scale(${1.1 - 0.1 * rise(local)})`,
          }}
        >
          {source.real ? (start ? "01" : "02") : start ? "3" : "4"}
        </div>
      )}
      {!middle && <Label x={112} y={869} size={40} text={source.real ? (start ? "Web" : "iOS") : "Tests passed"} />}
      {start && !source.real ? (
        <Terminal time={HANDOFF.holdSec} x={691} y={232} w={1180} angle={-2 + local} />
      ) : start || (middle && t >= 4) ? (
        <Web name={start ? "request" : "detail"} x={start ? 745 : 842} y={266} w={start ? 1100 : 1050} />
      ) : (
        <Phone
          source={source}
          x={1065}
          y={555 - h(source, w) * 0.642}
          w={w}
          n={middle ? 4 : 5}
          angle={2 - local * 1.3}
          light
        />
      )}
    </AbsoluteFill>
  );
}

function Film(source: Source) {
  const frame = useCurrentFrame();
  const { id: raw, width: w, height } = useVideoConfig();
  const id = raw as Edit;
  const card = cards.find((name) => name === raw);
  if (card)
    return (
      <AbsoluteFill style={{ fontFamily: "Inter", overflow: "hidden" }}>
        <Fonts />
        <PrivateFrames.Provider value={source.pictures}>
          <Card id={card} source={source} />
        </PrivateFrames.Provider>
      </AbsoluteFill>
    );
  const t = frame / fps;
  const scene = { source, id, t, w, height };
  const shots = { Walkthrough: Walk, Relay, Signal, Desk, Pocket, Strip: Banner, Cabin: Banner, Recall: Find };
  const Shot = shots[id];
  const cuts = {
    Signal: [2, 4, 6, 8, 10],
    Walkthrough: [4, 9, 14, 24, 30, 34, 42],
    Desk: [4, 8, 13, 17],
    Pocket: [4, 9, 13],
    Relay: [2, 4, 6, 8],
    Recall: [9.5],
    Strip: [],
    Cabin: [],
  };
  const cut = cuts[id].find((a) => Math.abs(t - a) < 0.33);
  const phase = cut === undefined ? 0 : glide(t - cut + 0.33, 0.66);
  const end = id === "Recall" && t >= 9.5;
  return (
    <AbsoluteFill style={{ fontFamily: "Inter", background: ink, overflow: "hidden" }}>
      <Fonts />
      {!isBanner(id) && <Audio src={staticFile(id + ".wav")} />}
      <PrivateFrames.Provider value={source.pictures}>
        {end ? <End {...scene} t={t - 9.5} /> : <Shot {...scene} />}
      </PrivateFrames.Provider>
      {cut !== undefined && (
        <AbsoluteFill
          style={{
            background: `linear-gradient(118deg, ${fire} 6%, ${gold} 70%, ${ivory})`,
            transform: `translateX(${(phase - 0.5) * 275}%) skewX(-12deg) scaleX(1.39)`,
          }}
        />
      )}
      {!isBanner(id) && <AbsoluteFill style={{ background: ink, opacity: glide(t - edits[id].seconds + 0.35, 0.35) }} />}
    </AbsoluteFill>
  );
}

registerRoot(() => (
  <>
    {(Object.keys(edits) as Edit[]).map((id) => (
      <Composition
        key={id}
        id={id}
        component={Film}
        fps={fps}
        width={edits[id].width}
        height={edits[id].height}
        durationInFrames={edits[id].seconds * fps}
        defaultProps={{ real: false, native: false }}
      />
    ))}
    {cards.map((id) => (
      <Composition
        key={id}
        id={id}
        component={Film}
        fps={fps}
        width={1080}
        height={1350}
        durationInFrames={1}
        defaultProps={{ real: false, native: false }}
      />
    ))}
  </>
));

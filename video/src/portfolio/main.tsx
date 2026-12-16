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
import { Delivery } from "./Delivery";
import { transferAt } from "./transfer";
import { Card, Signal, cards } from "./Signal";
import { HERO_SESSIONS, HANDOFF } from "../demo/story";
import {
  at,
  PrivateFrames,
  Brand,
  CabinArt,
  blue,
  glide,
  ink,
  ivory,
  ochre,
  sage,
  phoneHeight,
  Text,
  mono,
  paper,
  Phone,
  rise,
  serif,
  Terminal,
  unit,
  Web,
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

const first = (t: number) =>
  HERO_SESSIONS[0].window.startSec + unit(t) * (HANDOFF.holdSec - HERO_SESSIONS[0].window.startSec);

function Banner({ t, id, source }: Scene) {
  const phase = (t * 2 * Math.PI) / 5;
  if (id === "Cabin") {
    const drift = 49 * (1 - Math.cos(phase));
    return (
      <AbsoluteFill style={{ background: paper }}>
        <CabinArt x={555 - drift * 0.52} y={43 - drift * 0.18} w={1052 + drift} />
        <Brand x={62} y={159} size={79} />
        <Text x={69} y={286} w={535} size={33} weight={430}>
          Search your coding sessions
        </Text>
      </AbsoluteFill>
    );
  }
  const n = t < 1.95 || t >= 4.65 ? 3 : t < 3 ? 4 : 5;
  const w = n === 3 ? 438 : 488;
  return (
    <AbsoluteFill style={{ background: sage }}>
      <Brand x={72} y={63} size={45} />
      <Text x={68} y={176} w={742} size={68} font={serif}>
        {source.real ? "A saved session on iOS" : "Continue a Claude Code session on iOS"}
      </Text>
      <Phone
        x={893 + 8 * Math.sin(phase)}
        y={source.native && n !== 3 ? 487 - phoneHeight(source, w) * 0.804 : 451 - phoneHeight(source, w)}
        tap={t - 1.76}
        w={w}
        n={n}
        light
        source={source}
        angle={-3}
      />
    </AbsoluteFill>
  );
}

type Scene = { source: Source; id: Edit; t: number };

function Colophon({ t, square = false }: { t: number; square?: boolean }) {
  return (
    <AbsoluteFill style={{ background: paper }}>
      <Brand x={square ? 193 : 564} y={square ? 232 : 147} size={square ? 119 : 135} />
      <CabinArt x={square ? -147 : 106} y={square ? 447 : 340} w={(square ? 1390 : 1730) + 26 * glide(t, 4)} />
    </AbsoluteFill>
  );
}

function Opener({ t, source }: Scene) {
  const w = 444;
  return (
    <AbsoluteFill style={{ background: ochre }}>
      <Brand x={101} y={69} size={49} url={false} />
      <Text x={94} y={184} w={1020} size={98} weight={550} font={serif}>
        {source.real ? "Reading a session on your iPhone" : "How to use Claude Code from your iPhone"}
      </Text>
      {source.real ? (
        <Web x={104} y={523} w={1110} name="request" />
      ) : (
        <Terminal x={102} y={479 - 12 * glide(t, 4)} w={1042} time={first(t / 4)} />
      )}
      <Phone source={source} light={!source.real} x={1338} y={57 + 55 * (1 - rise(t, 1.2))} w={w} n={3} />
    </AbsoluteFill>
  );
}

function Walk(scene: Scene) {
  const { t, source } = scene;
  if (t < 4) return <Opener {...scene} />;
  if (t >= 42) return <Colophon t={t - 42} />;
  if (t >= 34) return <Find {...scene} t={t - 34} />;
  if (t < 9) {
    return (
      <AbsoluteFill style={{ background: paper }}>
        <Text x={103} y={82} w={1630} size={67}>
          {source.real ? "The original message on the web" : "Start the session on your Mac with Longhouse."}
        </Text>
        {!source.real && (
          <Text x={108} y={199} size={48} w={855} font={mono}>
            $ longhouse claude
          </Text>
        )}
        {source.real ? (
          <Web name="request" x={190} y={202} w={1540} />
        ) : (
          <Terminal x={260} y={309} w={1400} time={first((t - 4.3) / 3.4)} />
        )}
      </AbsoluteFill>
    );
  }
  if (!source.real && t >= 17.7 && t < 24) return <Delivery id="Walkthrough" source={source} />;
  const phone = t >= 14 && (t < 24 || t >= 30);
  if (phone) {
    const result = t >= 30;
    const zoom = result ? 1 : glide(t - 15.7, 2.1);
    const w = 418 + 328 * zoom;
    const line = source.real
      ? result
        ? "The reply in the iOS app"
        : "Open the conversation on your phone."
      : result
        ? "The new test passes on the Mac."
        : "Claude fixed the bug in the inventory count.";
    return (
      <AbsoluteFill style={{ background: sage }}>
        <Brand x={104} y={77} size={48} />
        <Text x={96} y={340} w={825} size={94} font={serif}>
          {line}
        </Text>
        <Phone
          source={source}
          light={!source.real}
          x={1396 - w / 2}
          y={530 - phoneHeight(source, w) * (0.5 + 0.164 * zoom)}
          w={w}
          n={result ? 5 : t < 20 ? 3 : 4}
        />
      </AbsoluteFill>
    );
  }
  const timeline = t < 14;
  const terminal = t >= 27.5 && !source.real;
  const z = glide(t - (timeline ? 9.6 : 24), 2.8);
  const caption = source.real
    ? timeline
      ? "The reply appears in the same thread."
      : "Here’s the exchange on the web."
    : timeline
      ? "The session appears in your Longhouse timeline."
      : terminal
        ? "Claude reruns the tests on the Mac."
        : "You can also follow the session in your browser.";
  return (
    <AbsoluteFill style={{ background: paper }}>
      <Text x={94} y={64} w={1770} size={62}>
        {caption}
      </Text>
      {terminal ? (
        <Terminal x={210} y={216} w={1500} time={transferAt("Walkthrough", Math.round((24 + (t - 27.5) * 2) * fps)).time} />
      ) : (
        <Web
          name={source.real ? "detail" : timeline ? "timeline" : "detail"}
          x={96 - 40 * z}
          y={190}
          w={1728 + 80 * z}
          pointer={timeline && !source.real ? [0.47 - 0.28 * z, 0.29 - 0.115 * z] : undefined}
          click={t - 13.58}
        />
      )}
    </AbsoluteFill>
  );
}

function Find({ t, source }: Scene) {
  const zoom = glide(t - 4.6, 1.2);
  const width = 1660 + 48 * zoom;
  const webName = source.real ? (t < 3 ? "request" : "detail") : t < 2 ? "timeline" : t < 4.5 ? "hits" : "search";
  const move = glide(t - 2.6, 1.38);
  const x = 0.065 + move * 0.88;
  return (
    <AbsoluteFill style={{ background: blue }}>
      <Brand x={119} y={55} size={43} />
      <Text x={115} y={150} w={1740} size={71}>
        {source.real ? "Reading a saved conversation" : "Search across Claude Code and Codex sessions"}
      </Text>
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
            boxShadow: "0 18px 60px #000c,0 0 0 2px #18150d",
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

function Desk({ t, source }: Scene) {
  if (t >= 17) return <Colophon t={t - 17} square />;
  if (t < 6)
    return (
      <AbsoluteFill style={{ background: blue }}>
        <Brand x={66} y={62} size={51} />
        <Text x={837} y={78} w={240} size={29} font={mono}>
          {source.real ? "Web" : "Mac"}
        </Text>
        <Text x={57} y={193} w={737} size={96} font={serif}>
          {source.real ? "Session history on the web" : "Did we test the empty shelf?"}
        </Text>
        {source.real ? (
          <Web name="request" x={54} y={458} w={972} />
        ) : (
          <Terminal x={46} y={468 - 18 * glide(t, 6)} w={988} time={first(t / 4.6)} />
        )}
      </AbsoluteFill>
    );
  if (!source.real && t >= 8 && t < 14) return <Delivery id="Desk" source={source} />;
  const w = 706 - 54 * glide(t - 9, 4);
  return (
    <AbsoluteFill style={{ background: blue }}>
      <Phone
        source={source}
        light
        x={(1080 - w) / 2}
        y={1003 - phoneHeight(source, w)}
        w={w}
        n={t < 10 ? 3 : t < 13 ? 4 : 5}
      />
      <div style={{ ...at(0, 0, 1080, 158), background: blue }}>
        <Brand x={58} y={43} size={48} />
        <Text x={837} y={60} w={320} size={29} font={mono}>
          iPhone
        </Text>
      </div>
    </AbsoluteFill>
  );
}

function Pocket({ t, source }: Scene) {
  const zoom = glide(t - 2, 1.65);
  const w = 602 + 344 * zoom - 140 * glide(t - 10, 4);
  const n = t < 5.5 ? 3 : t < 9 ? 4 : 5;
  return (
    <AbsoluteFill style={{ background: "#e9ac8d" }}>
      <Phone
        source={source}
        x={(1080 - w) / 2}
        y={1710 - phoneHeight(source, w)}
        w={w}
        n={n}
        checkout
        light
        tap={t - 5.31}
      />
      <div style={{ ...at(0, 0, 1080, 330 + 150 * zoom), background: "#e9ac8d" }}>
        <Brand x={72} y={135} size={60} />
        <div style={{ opacity: 1 - glide(t - 11.2, 0.5) + glide(t - 11.7, 0.5) }}>
          <Text x={73} y={246} w={940} size={55}>
            {source.real
              ? "Session history on iOS"
              : t < 11.7
                ? "Rerunning a flaky test"
                : "The Mac ran the test 100 times."}
          </Text>
        </div>
      </div>
    </AbsoluteFill>
  );
}

function Relay({ t, source, id }: Scene) {
  if (!source.real) return <Delivery id={id === "WebRelay" ? "WebRelay" : "Relay"} source={source} />;
  const w = 635;
  return (
    <AbsoluteFill style={{ background: paper }}>
      <Brand x={64} y={65} size={51} />
      <Text x={73} y={254} size={32} w={900} font={mono}>
        Web
      </Text>
      <Web name={t < 4 ? "request" : "detail"} x={66} y={326} w={1060} />
      <div style={{ ...at(1170, 0, 750, 1080), background: sage }}>
        <Phone light source={source} x={57} y={1010 - phoneHeight(source, w)} w={w} n={t < 3 ? 3 : t < 7.3 ? 4 : 5} />
        <div style={{ ...at(0, 0, 750, 145), background: sage }}>
          <Text x={66} y={62} size={32} w={660} font={mono}>
            Longhouse on iPhone
          </Text>
        </div>
      </div>
    </AbsoluteFill>
  );
}

function Film(source: Source) {
  const frame = useCurrentFrame();
  const { id: raw } = useVideoConfig();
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
  const scene = { source, id, t };
  const shots = {
    Walkthrough: Walk,
    Relay,
    WebRelay: Relay,
    Signal,
    Desk,
    Pocket,
    Strip: Banner,
    Cabin: Banner,
    Recall: Find,
  };
  const Shot = shots[id];
  const turn = id === "Signal" && [2, 4, 6, 8, 10].find((a) => (source.real || a !== 6) && Math.abs(t - a) < 0.18);
  const wipe = turn ? glide(t - turn + 0.18, 0.36) : 0;
  return (
    <AbsoluteFill style={{ fontFamily: "Inter", background: ink, overflow: "hidden" }}>
      <Fonts />
      {!isBanner(id) && <Audio src={staticFile(id + ".wav")} />}
      <PrivateFrames.Provider value={source.pictures}>
        <Shot {...scene} />
      </PrivateFrames.Provider>
      {turn && (
        <AbsoluteFill
          style={{
            background: paper,
            transform: "translateY(" + (wipe * 202 - 101) + "%)",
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

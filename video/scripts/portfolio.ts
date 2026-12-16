import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { basename, join, relative, resolve, sep } from "node:path";
import { parseArgs } from "node:util";
import { chromium } from "../../scripts/playwright-store-auto.mjs";
import { storeDir } from "../../scripts/playwright-store.mjs";
import { cards } from "../src/portfolio/Signal";
import { edits, fps, isBanner, type Edit } from "../src/portfolio/edits";
import { readSession } from "./session";
import { screens } from "./screens";
import { gallery } from "./gallery";
import { score } from "./score";

const { values: flags } = parseArgs({
  options: {
    mock: { type: "boolean" },
    real: { type: "string" },
    ios: { type: "string" },
    only: { type: "string" },
    posters: { type: "boolean" },
    gifs: { type: "boolean" },
  },
});
if (!!flags.mock === (flags.real !== undefined) || flags.real === "" || (flags.real && flags.ios !== undefined)) {
  throw Error("Choose --mock [--ios DIR] or --real FILE. Optional --only Desk,Strip, --gifs and --posters");
}
const ffmpeg = !flags.posters && (flags.gifs || process.env.FFMPEG) ? Bun.which(process.env.FFMPEG ?? "ffmpeg") : undefined;
if (ffmpeg === null) throw Error("Set FFMPEG to an FFmpeg executable or install ffmpeg on PATH");
const session = flags.real ? readSession(flags.real) : undefined;
const video = resolve(import.meta.dir, "..");

// Remotion opens several pages at once. Use Playwright's headless shell
// for that render pool, pinned to the same revision as the capture browser.
function bundledShell() {
  const folder = relative(storeDir(), chromium.executablePath()).split(sep)[0];
  if (!/^chromium-\d+$/.test(folder)) return;
  const root = join(storeDir(), folder.replace("chromium-", "chromium_headless_shell-"));
  if (!existsSync(root)) return;
  const file = readdirSync(root, { recursive: true }).find((name) => /^chrome-headless-shell(\.exe)?$/.test(basename(name)));
  return file && join(root, file);
}
const shell = process.env.CHROME_SHELL || bundledShell();
process.umask(0o077);
const home = resolve(video, "../artifacts/portfolio", session ? "private" : "mock");
mkdirSync(home, { recursive: true });
const all = (Object.keys(edits) as Edit[]).filter((id) => !session || id !== "WebRelay");
const ids = flags.only ? (flags.only.split(",").filter((id) => id !== "Cards") as Edit[]) : all;
if (!ids.every((id) => all.includes(id))) throw Error("Unknown cut. Choose from " + all.join(", "));
const out = mkdtempSync(join(home, "run-"));
const work = mkdtempSync(join(home, ".assets-"));
console.log(out);
try {
  // Remotion serves public-dir on a network interface. Keep private pixels
  // outside it. Pass only to the renderer, never to the static asset server.
  const assets = join(work, "public");
  mkdirSync(assets);
  const capture = session ? join(work, "private") : assets;
  const send = await screens(capture, session, flags.ios, ids.includes("WebRelay"));
  const props = join(work, "props.json");
  const pictures = session
    ? Object.fromEntries(
        readdirSync(capture).map((file) => [
          file.replace(/\.png$/, ""),
          "data:image/png;base64," + readFileSync(join(capture, file)).toString("base64"),
        ]),
      )
    : undefined;
  writeFileSync(props, JSON.stringify({ real: !!session, native: !!flags.ios, pictures, send }));
  for (const file of ["inter-latin", "fraunces-latin", "jetbrains-mono-regular"]) {
    copyFileSync(resolve(video, "../web/public/fonts/" + file + ".woff2"), join(assets, file + ".woff2"));
  }
  copyFileSync(resolve(video, "../web/branding/longhouse-logo-master.svg"), join(assets, "mark.svg"));
  copyFileSync(resolve(video, "../web/public/images/landing/longhouse.webp"), join(assets, "cabin.webp"));
  const publicDir = "--public-dir=" + assets;
  function run(...args: string[]) {
    const r = Bun.spawnSync(
      [
        "node",
        "node_modules/@remotion/cli/remotion-cli.js",
        ...args,
        publicDir,
        ...(shell
          ? ["--browser-executable=" + shell]
          : ["--chrome-mode=chrome-for-testing", "--browser-executable=" + chromium.executablePath()]),
        "--log=error",
        "--concurrency=12",
        "--props=" + props,
      ],
      { cwd: video, stdout: "inherit", stderr: "inherit" },
    );
    if (!r.success) throw Error("Render failed");
  }
  const entry = "src/portfolio/main.tsx";
  if (!flags.only || flags.only.split(",").includes("Cards")) {
    for (const card of cards) run("still", entry, card, join(out, card + ".png"));
  }
  for (const id of ids) {
    console.log(id);
    if (!isBanner(id)) writeFileSync(join(assets, id + ".wav"), score(id, !!session));
    run("still", entry, id, join(out, id + ".png"), "--frame=" + Math.round(edits[id].poster * fps));
    if (flags.posters) continue;
    const movie = join(out, id + ".mp4");
    const master = ffmpeg && !isBanner(id) ? join(work, id + ".mp4") : movie;
    run("render", entry, id, master, "--crf=16", "--pixel-format=yuv420p");
    if (ffmpeg && !isBanner(id)) {
      // Mux the original score to the exact ad length without a padded tail.
      const track = Bun.spawnSync(
        [
          ffmpeg,
          "-nostdin",
          "-v",
          "error",
          "-i",
          master,
          "-i",
          join(assets, id + ".wav"),
          "-map",
          "0:v",
          "-map",
          "1:a",
          "-c:v",
          "copy",
          "-c:a",
          "aac",
          "-b:a",
          "256k",
          "-af",
          "pan=stereo|c0=c0|c1=c0,volume=-0.7dB",
          "-movflags",
          "+faststart",
          movie,
        ],
        { stderr: "inherit" },
      );
      if (!track.success) throw Error("Could not mix audio for " + id);
    }
    const handoff = !session && (id === "Relay" || id === "WebRelay");
    if (flags.gifs && ffmpeg && (isBanner(id) || handoff)) {
      const frames = handoff ? "trim=start=0.5:end=5.5,setpts=PTS-STARTPTS,fps=20,scale=960:540" : "fps=12,scale=750:250";
      const palette =
        frames +
        ":flags=lanczos,split[s0][s1];" +
        "[s0]palettegen=max_colors=120:stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=4";
      const gif = Bun.spawnSync(
        [ffmpeg, "-nostdin", "-v", "error", "-i", movie, "-vf", palette, "-loop", "0", join(out, id + ".gif")],
        { stderr: "inherit" },
      );
      if (!gif.success) throw Error("Could not encode GIF for " + id);
    }
  }
  if (!session && !flags.only && !flags.posters) gallery(out);
  console.log(session ? "Private replay. Review for sensitive text before sharing." : "Scripted demo.", out);
} finally {
  rmSync(work, { recursive: true, force: true });
}

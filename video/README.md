# Longhouse films

Run from the repository root with Bun and Node installed.

```sh
bun install --frozen-lockfile
(cd video && bun install --frozen-lockfile)
bun video/scripts/portfolio.ts --mock
```

Open `index.html` in the printed run directory under `artifacts/portfolio/mock`.
The full mock run makes eight MP4s, matching covers, four posters, and two
caption options per piece. The gallery works offline. The score is synthesized
locally. Both five-second loops are silent.

| Cut | Length | Frame |
| --- | --- | --- |
| Walkthrough | 46 s | 1920 × 1080 |
| Desk | 20 s | 1080 × 1080 |
| Pocket | 16 s | 1080 × 1920 |
| Recall | 12 s | 1920 × 1080 |
| Signal | 12 s | 1080 × 1920 |
| Relay | 10 s | 1920 × 1080 |
| Strip and Cabin | 5 s | 1500 × 500 |
| Cards | Four PNGs | 1080 × 1350 |

Use `--only Desk,Signal` to make individual cuts or `--posters` to inspect
one still per cut. Add `--gifs` for 750 × 250 animated versions of the two
banners. This needs FFmpeg on your path or the `FFMPEG` executable path.
With `--gifs` or `FFMPEG` set, the films also get an exact-length stereo mix.
The default Remotion export can add a fraction of a second of audio padding.
Use `CHROME_SHELL` to select an installed headless shell.
The default browser comes from the repository's Playwright store.

## What appears on screen

Mock mode uses scripted turns, the recorded terminal grid from the landing
demo and fresh captures of the web app with its API sealed. By default the
phone shows the app's iOS transcript document rendered in Chromium. For
native headers and controls, capture the debug fixtures on a Mac with Xcode
and an available, shut-down iPhone simulator. The script works on a temporary
clone and deletes it on exit.

```sh
bash video/scripts/capture-ios.sh
bun video/scripts/portfolio.ts --mock --ios artifacts/film-ios
```

The same command accepts a directory of the nine PNGs from that script
(`dark`, `light` and `checkout`, each at stages 3, 4 and 5). Inspect them before
use. The typing, taps, camera moves and cuts are composited. This is an edited
demonstration. No instruction reaches a live provider.

## Replay a private conversation

```sh
bun video/scripts/portfolio.ts --real "$SESSION_FILE" --only Desk --posters
bun video/scripts/portfolio.ts --real "$SESSION_FILE" --only Desk
```

Choose one local Claude Code or Codex JSONL log or a Longhouse chat replay
JSON from `scripts/qa/export-ios-chat-replay.py`. The renderer takes the most
recent user message with a subsequent assistant message and the last reply
to it. It shows excerpts of up to 360 characters in the web and iOS transcript
renderers. Project, machine, time and status are staged. The real cuts skip
the scripted terminal recording and use separate text. Cabin and Source are
brand artwork and have no session footage.

Private output goes under `artifacts/portfolio/private`. It has no gallery or
ready-to-post captions. **Visible text can contain secrets.** Review the entire
video before sharing. A poster only shows one moment. The two modes cannot be
combined, and native fixture images belong only to mock mode.

## Check an edit

Run `bun test video/scripts/session.test.ts` and `(cd video && bun run typecheck)`.
Open the actual exports and check the beginning, each cut, the phone send,
the final response and both sides of the banner loops. Check the agent and
machine labels as well as the text of the messages. Keep captures and movies
outside Git.

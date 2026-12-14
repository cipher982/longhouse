# Longhouse

**Remote control for your coding agents.**

Watch any Claude Code, Codex, Cursor, OpenCode, Antigravity, Pi, or OMP session live from the web. Search everything they have done. Send your next instruction to a session launched through Longhouse while the agent keeps running in its real terminal on your machine. Apache-2.0 open core.

![Longhouse timeline: one searchable view of your coding-agent sessions across providers and machines](web/public/images/landing/timeline-preview.png)

## What it does

Agent history is scattered across `~/.claude`, terminal scrollback, and one log directory per tool. Longhouse gathers it in one place:

- **Find any past session.** One timeline and full-text search across every provider and machine.
- **Control live work remotely.** Launch a session through Longhouse, then send, interrupt, steer, or resume it later, for the providers that support each operation.
- **Own your history.** The archive is SQLite on your Runtime Host. Provider clients still talk to their providers as usual.

Longhouse does not replace a provider's agent or terminal UI, and you keep your existing provider accounts. A bare provider CLI stays observable through its native archive. A managed launch such as `longhouse claude` keeps the stock terminal and adds a Longhouse control path. The timeline shows only the controls a session can actually perform.

## Parts

| Part | What it is | Runs on |
|---|---|---|
| Machine Agent | Rust engine (`longhouse-engine`) that ships session events and heartbeats | each dev machine |
| Runtime Host | `longhouse-server`: pure-Rust API, bundled web UI, SQLite | an always-on box, or your laptop for a trial |

The system map and vocabulary (Shadow, Helm, Console, recall, wall) are in [`ARCHITECTURE.md`](ARCHITECTURE.md). The product thesis is in [`VISION.md`](VISION.md).

## Install

Longhouse runs on macOS (Apple silicon), Linux (x64 and arm64, glibc 2.28 or newer), and Windows through WSL. Linux distributions built on musl, such as Alpine, are not supported.

**Shell installer**:

```bash
curl -fsSL https://get.longhouse.ai/install.sh | LONGHOUSE_URL='<your Longhouse address>' bash
```

Replace `<your Longhouse address>` with your Runtime Host's address. It installs the native pair (`longhouse` and `longhouse-engine`), asks what existing history to import, stores the Runtime Host address, opens a browser to approve this machine, and starts the Machine Agent. On macOS it also installs `Longhouse.app` into `/Applications` when the account can write there.

**No Runtime Host yet?** Get a free hosted one during the alpha: sign up at https://longhouse.ai/signup, verify your email, and launch your free Longhouse from the dashboard. When it is ready, its address is `https://yourname.longhouse.ai`; run the installer above with it. Or run one on this machine as a trial. It serves `http://127.0.0.1:8080` with sign-in off and stops when the machine does.

```bash
curl -fsSL https://get.longhouse.ai/install.sh | bash   # the native Machine Agent: longhouse, longhouse-engine
curl -LsSf https://astral.sh/uv/install.sh | sh         # skip if you already have uv
uv tool install --python 3.12 longhouse                 # installs longhouse-server
longhouse-server onboard                                # starts it, connects this machine, asks what to import
```

Skip the first line if `longhouse` is already installed. Without the native pair, `onboard` still downloads `longhouse-engine` to import your sessions, but the `longhouse` commands below (`machine scope`, `local-health`, managed launches) are missing. Keep `--python 3.12`: on a machine without Python, uv otherwise picks the newest Python, which some dependencies do not ship for yet. `onboard` leaves `longhouse-server recall`, `tail` and `sessions` pointed at the trial, and `http://127.0.0.1:8080` opens on the timeline. Without systemd (WSL by default, a container) `onboard` imports once and nothing syncs after that until you keep `longhouse-engine connect` running; the Machines page and `longhouse local-health` say so.

### What gets imported

Old transcripts can hold code and secrets from any project you ever ran an agent in. A new machine imports everything on it by default, newest first. A hosted workspace stops at its import limit (half of the plan's storage, so new sessions still fit) and the rest stays on your computer; imported images are shrunk. The installer asks and shows what will import; choose "from now on" or a date instead if you prefer, and it imports everything without a terminal. `LONGHOUSE_IMPORT_SCOPE=now|all|2026-09-01` answers it non-interactively. Machines that were already shipping before scopes existed keep shipping everything.

```bash
longhouse machine scope                        # current scope and what it leaves out
longhouse machine scope --project ~/git/app    # also import one project's full history
longhouse machine scope --since all            # everything on this computer
```

Sessions outside the scope are not uploaded. Widening the scope backfills what became eligible. Narrowing it stops further imports but does not recall what was already uploaded or queued.

### Uninstall

```bash
longhouse uninstall --dry-run   # show what would be removed
longhouse uninstall             # revoke this machine's token, stop the service, remove hooks and binaries
                                # (--purge also deletes ~/.longhouse)
```

`longhouse auth --clear` alone revokes the device token and deletes the stored credentials. Sessions already uploaded stay in the Runtime Host archive until you delete them there. To cut off a machine you cannot reach, revoke it under Settings, Devices on the Runtime Host.

## First session

```bash
longhouse claude       # managed Claude Code session
longhouse codex        # managed Codex app-server session
longhouse opencode     # managed OpenCode server session
longhouse cursor       # managed Cursor PTY session
longhouse pi           # managed Pi TUI session
longhouse omp          # managed Oh My Pi TUI session
longhouse antigravity  # managed Antigravity hook session
```

Managed sessions keep the provider's native client and identity and add a session-scoped control path. Bare provider sessions stay Shadow: searchable and observable, not controlled. Console sends a turn to a connected machine without a terminal.

What each provider supports is declared in [`schemas/managed_providers.yml`](schemas/managed_providers.yml) and shown in the product's provider view. This README does not repeat it.

The web UI is at `http://localhost:8080` for a local Runtime Host. Server-side commands use `longhouse-server`:

```bash
longhouse-server status --json
longhouse-server recall "that auth refresh bug from last week"
longhouse-server sessions list
longhouse-server tail <session-id>
```

## Self-host on an always-on box

A laptop Runtime Host stops when the laptop sleeps. For durability, run it on a VPS, homelab, or Mac mini and point your dev machines at it. Hosted instances (we run the Runtime Host) are free during the alpha at https://longhouse.ai/signup.

On the always-on box:

```bash
curl -LsSf https://astral.sh/uv/install.sh | sh   # skip if you already have uv
uv tool install --python 3.12 longhouse
longhouse-server init --host 0.0.0.0 --domain longhouse.example.com   # asks for a password once
```

`init` saves the password hash and two generated secrets to `~/.longhouse/server.env` (readable only by you), which `longhouse-server serve` reads on every start, and installs a service that starts Longhouse at boot: a systemd system service when run as root, a systemd user service otherwise, launchd on macOS. A user service starts at boot only with lingering on (`sudo loginctl enable-linger $USER`; `init` says so). Run `init` again any time: it keeps what it saved (`--reset-password` picks a new password). Without a service: `longhouse-server init --no-service`, then `longhouse-server serve --host 0.0.0.0` whenever you start it. Non-interactive: set `LONGHOUSE_PASSWORD`.

On each dev machine:

```bash
curl -fsSL https://get.longhouse.ai/install.sh | bash   # asks what history to import
longhouse auth --url https://longhouse.example.com
longhouse machine repair --repair-service
```

`longhouse auth` opens a browser on that machine to approve it. A machine with no browser (a server you reach over SSH) prints the approval link and an `ssh -L` line to open it from your laptop, or skips the browser with a device token:

1. On the Runtime Host's web UI, open Settings, Devices and choose **Create server command** with the machine's name.
2. Run the one-line server command it shows on that machine. It installs Longhouse, stores the token and starts the Machine Agent. By hand it is:

```bash
LONGHOUSE_DEVICE_TOKEN=zdt_... longhouse auth --url https://longhouse.example.com
longhouse machine repair --repair-service
```

The Machine Agent service needs a systemd user session on Linux (log in over SSH, not `su`; `sudo loginctl enable-linger $USER` keeps it running after you log out). Where there is no systemd, such as a container, run `longhouse-engine connect` yourself.

Binding beyond localhost without auth is refused: `longhouse-server serve` exits and points at `longhouse-server init`. If a trusted reverse proxy already authenticates requests, pass `--allow-public-no-auth`. For TLS, put Caddy in front (`reverse_proxy 127.0.0.1:8080` is the whole config).

### Over Tailscale (no https)

If the box and your machines share a tailnet, skip the domain and proxy. Native clients, the macOS app, and the iPhone app accept plain `http://` to a Tailscale address (`100.x.y.z`, an `fd7a:115c:a1e0::` address, or a `*.ts.net` name).

```bash
longhouse-server init --host 0.0.0.0                   # on the box (once); it prints its Tailscale address
longhouse auth --url http://100.x.y.z:8080             # on each dev machine (or http://my-box.your-tailnet.ts.net:8080)
longhouse machine repair --repair-service
```

Other plain `http://` is refused. A LAN address (`192.168.x`, `10.x`, `172.16-31.x`, `*.local`) works only after you opt in with `longhouse auth --url http://192.168.1.20:8080 --allow-insecure-http` or `LONGHOUSE_ALLOW_INSECURE_HTTP=1`; the opt-in is stored with the address and warns on every use. When you open the Runtime Host itself over plain http on a LAN address, the connect commands on its Machines and Devices pages already include `LONGHOUSE_ALLOW_INSECURE_HTTP=1` and say so. A public address needs `https://`.

## Upgrade and repair

Upgrade both halves; they are installed separately and should stay on the same release.

```bash
curl -fsSL https://get.longhouse.ai/install.sh | bash   # each machine: install or upgrade the native pair
longhouse-server upgrade                                # the Runtime Host: uv tool upgrade longhouse, then restarts its service
longhouse local-health --json                           # diagnose
longhouse machine repair                                # restart a configured machine
longhouse machine repair --repair-service               # install or repair its native service
```

`longhouse --help` lists the device commands and `longhouse-server --help` the Runtime Host ones.

## Telemetry

The shell installer and the first `longhouse-server serve` (which `onboard` runs) send anonymous install events to `control.longhouse.ai`: the installer reports that it started, how far it got and whether it worked; `serve` reports its first start once. Each event carries the event name, Longhouse version, OS, CPU type and a random install id; installer events add the shell and libc names. They never carry prompts, paths, secrets or session contents, and each prints a line saying so before it sends. Turn it off with `LONGHOUSE_TELEMETRY=0` or `DO_NOT_TRACK=1`; CI runs send nothing.

## Status

Pre-release and under active development. Providers with archive and managed control paths: Claude Code, Codex, Cursor, OpenCode, Antigravity, Pi, and OMP. The iOS client (`ios/`) handles APNs push when a session needs you; the beta is on TestFlight: <https://testflight.apple.com/join/CmEd5kY7>. Release process: [`RELEASE.md`](RELEASE.md).

Built by [David W. Rose](https://drose.io/) ([cipher982](https://github.com/cipher982)). Apache-2.0. See [`EDITIONS.md`](EDITIONS.md) for the open-core boundary, [`SECURITY.md`](SECURITY.md) to report a vulnerability, and [`TRADEMARKS.md`](TRADEMARKS.md) for name use.

## Contributing

```bash
git clone https://github.com/cipher982/longhouse.git
cd longhouse
make dev-demo   # disposable local Runtime Host with seeded demo data and the web UI; no account needed
make test       # backend unit tests
```

`make dev` runs the web UI with hot reload against a Runtime Host this machine is already connected to with `longhouse auth`.

[`CONTRIBUTING.md`](CONTRIBUTING.md) covers setup, test tiers, codegen, and the code map. Issues: <https://github.com/cipher982/longhouse/issues>

<!-- readme-test: verifies install from source and health endpoint -->
```readme-test
{
  "name": "longhouse-serve-health",
  "mode": "smoke",
  "workdir": ".",
  "timeout": 600,
  "env": {
    "AUTH_DISABLED": "1",
    "SKIP_DEMO_SEED": "1"
  },
  "steps": [
    "bun install --frozen-lockfile --silent",
    "(cd web && bun run build)",
    "python3 scripts/build/generate_build_identity.py",
    "(cd runtime-host && cargo build --locked --bin longhouse-server)",
    "LONGHOUSE_SERVER_BIN=\"$PWD/runtime-host/target/debug/longhouse-server\" scripts/qa/readme-serve-health-smoke.sh"
  ],
  "cleanup": []
}
```

<!-- onboarding-contract:start -->
```json
{
  "workdir": "/tmp/longhouse-onboarding",
  "steps": [
    "cd {{WORKDIR}} && python3 scripts/build/generate_build_identity.py",
    "cd {{WORKDIR}}/web && bun install --silent && LONGHOUSE_BUILD_IDENTITY={{WORKDIR}}/server/zerg/build_identity.json bun run build",
    "cd {{WORKDIR}}/runtime-host && cargo build --locked --bin longhouse-server",
    "cd {{WORKDIR}}/e2e && bun install --silent",
    "mkdir -p {{WORKDIR}}/.qa-home/.longhouse",
    "cd {{WORKDIR}} && HOME={{WORKDIR}}/.qa-home LONGHOUSE_DATA_DIR={{WORKDIR}}/.qa-home/.longhouse FRONTEND_DIST_DIR={{WORKDIR}}/web/dist LONGHOUSE_BUILD_IDENTITY={{WORKDIR}}/server/zerg/build_identity.json LONGHOUSE_EMBEDDING_PROJECTOR_DISABLED=1 setsid {{WORKDIR}}/runtime-host/target/debug/longhouse-server serve --host 127.0.0.1 --port 8080 --auth-disabled --database {{WORKDIR}}/.qa-home/.longhouse/longhouse.db > {{WORKDIR}}/.qa-home/server.log 2>&1 < /dev/null & echo $! > {{WORKDIR}}/.qa-home/server.pid",
    "python3 -c 'import json,urllib.request; p=json.load(urllib.request.urlopen(\"http://127.0.0.1:8080/api/health\")); assert p.get(\"status\") == \"healthy\", p'",
    "cd {{WORKDIR}}/e2e && PLAYWRIGHT_BASE_URL=http://127.0.0.1:8080 bunx playwright test --config playwright.onboarding.config.js --project onboarding-chromium"
  ],
  "cleanup": [
    "if [ -f {{WORKDIR}}/.qa-home/server.pid ]; then kill \"$(cat {{WORKDIR}}/.qa-home/server.pid)\" 2>/dev/null || true; fi",
    "rm -rf {{WORKDIR}}/.qa-home"
  ],
  "primary_route": "/timeline",
  "cta_buttons": [
    {
      "label": "Machines",
      "selector": "button:has-text(\"Machines\")"
    }
  ]
}
```
<!-- onboarding-contract:end -->

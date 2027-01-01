# <img src="web/branding/longhouse-logo-dark.svg" width="42" alt=""> Longhouse

**Search Claude Code and Codex session history across machines.**

Remember fixing a bug but forgot which agent you asked, or on which computer? [Search your sessions](https://longhouse.ai/docs/search) by error message and open the conversation that led to the fix. Longhouse also indexes sessions from Cursor, OpenCode, Antigravity, Pi, OMP and Grok Build.

Start a session with `longhouse claude` or `longhouse codex` to [send the next instruction from your phone](https://longhouse.ai/docs/remote-control). The agent runs on your computer. Sessions you import from a bare CLI stay searchable without giving Longhouse control.

[Try a sample search without an account](#try-a-sample-search) · [Self-host for free](#self-host-on-an-always-on-box) · [Hosted pricing and beta](https://longhouse.ai/pricing) · Apache-2.0 open core

![Longhouse timeline: one searchable view of your coding-agent sessions across providers and machines](web/public/images/landing/timeline-preview.png)

## Try a sample search

On Linux or an Apple silicon Mac, [inspect the script](https://longhouse.ai/try.sh) or run it in your terminal.

```bash
curl -fsSL https://longhouse.ai/try.sh | bash
```

The script downloads the signed server to a temporary directory and searches sample sessions for `sliding-window`. Look for “Tighten sliding-window rate limiter on auth routes” in the JSON. The script stops the server and removes the directory on exit. It skips personal history and installer telemetry.

## Parts

| Part | What it is | Runs on |
|---|---|---|
| Machine Agent | Rust engine (`longhouse-engine`) that ships session events and heartbeats | each dev machine |
| Runtime Host | `longhouse-server`: pure-Rust API, bundled web UI, SQLite | an always-on box, or your laptop for a trial |

The system map and vocabulary (Shadow, Helm, Console, recall, wall) are in [`ARCHITECTURE.md`](ARCHITECTURE.md). The product thesis is in [`VISION.md`](VISION.md).

## Install

Longhouse is for Apple silicon Macs with macOS 14 or later. [Download Longhouse for Mac](https://github.com/cipher982/longhouse/releases/latest/download/Longhouse-macos-arm64.dmg), open it and search your past Claude Code and Codex conversations. That needs no account, and nothing leaves your Mac. The server also runs on Linux (x64 and arm64, glibc 2.28 or newer).

**Coming from PyPI?** The Python package is retired. Use the Mac app or the native installer below for current releases. Check [what gets uploaded](#what-gets-uploaded) before connecting a machine.

**Self-host on this computer**

On Linux or an Apple silicon Mac, run both lines in one terminal.

```bash
curl -fsSL https://get.longhouse.ai/install.sh | LONGHOUSE_OPEN_APP=0 bash &&
"$HOME/.local/bin/longhouse" setup
```

Choose project numbers to sync only those folders, including past and future sessions. Type `new` for future sessions in every project or `all` for everything. Transcripts can contain secrets. Set a password, sign in and approve the computer in your browser. Search the timeline as soon as the first session arrives.

Keep the terminal open. Ctrl-C stops the local server. Run `longhouse setup` to start it again with the same data and password. On Linux without a systemd user session, sync runs in this terminal too. To use a server that is already running, use `longhouse setup --url https://longhouse.example.com`.

**Shell installer for an existing address**

```bash
curl -fsSL https://get.longhouse.ai/install.sh | LONGHOUSE_URL='<your Longhouse address>' bash
```

Replace `<your Longhouse address>` with your Runtime Host's address. On a Mac it installs `Longhouse.app` and the native device pair (`longhouse` and `longhouse-engine`), then opens the app, which connects in your browser and asks which projects may sync.

**Need a server?** Self-host for free or sign up for Hosted at https://longhouse.ai/signup. Hosted costs $20/month. For a free beta seat, enter `LONGHOUSEBETA` at checkout while seats last. Continue with the beta only if the total is $0 and no card is required. Use its address, `https://yourname.longhouse.ai`, in the installer above. To try the server and web app locally with sample sessions:

```bash
curl -fsSL https://get.longhouse.ai/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
longhouse-server serve --demo   # open http://127.0.0.1:8080
```

`serve --demo` opens a loopback server with sample sessions and no sign-in, and stops when you press Ctrl-C. For a persistent local Runtime Host with your own data, set `LONGHOUSE_PASSWORD` and run `longhouse-server serve` (see Configuration in the docs).

### What gets uploaded

Transcripts can hold code and secrets, and Longhouse does not remove them. Longhouse.app lists the projects your agents worked in, with nothing selected. A project you leave out never uploads, old sessions or new, and a project you start later is held until you choose it. Change your choice with **Choose projects** in the menu bar. A session you start through Longhouse uploads even in a project you left out; only that session does. A hosted workspace stops importing history at its import limit, so new sessions still fit.

A computer connected without the app syncs only sessions that start from then on. `LONGHOUSE_IMPORT_SCOPE=now|all|2026-09-01` answers for the installer, and the commands below change it later. Setting a date replaces a choice of projects.

```bash
longhouse machine scope                        # current scope and what it leaves out
longhouse machine scope --project ~/git/app    # also import one project's full history
longhouse machine scope --since all            # everything on this computer
longhouse machine scope --account ~/.claude-work  # also a second Claude or Codex account
```

A second account's folder (the one `CLAUDE_CONFIG_DIR` or `CODEX_HOME` names) is never imported until you turn it on, even with `--since all`. `longhouse machine scope` lists the ones it finds.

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

Managed sessions keep the provider's native client and identity and add a session-scoped control path. Bare provider sessions stay Shadow: searchable and observable, not controlled. Grok Build sessions are always Shadow, because Longhouse has no launch command for it yet. Console sends a turn to a connected machine without a terminal.

What each provider supports is declared in [`schemas/managed_providers.yml`](schemas/managed_providers.yml) and shown in the product's provider view. This README does not repeat it.

The web UI is at `http://localhost:8080` for a local Runtime Host. Server-side inspection commands use `longhouse-server`:

```bash
longhouse-server status --json
longhouse-server db doctor --json
longhouse-server config show --json
```

## Self-host on an always-on box

A laptop Runtime Host stops when the laptop sleeps. For durability, run it on a VPS, homelab, or Mac mini and point your dev machines at it. See [Hosted pricing and beta availability](https://longhouse.ai/pricing). Manage your subscription at https://longhouse.ai/dashboard?manage=1.

On the always-on box, run these commands in a terminal. Enter the password twice when prompted. The terminal hides what you type.

```bash
curl -fsSL https://get.longhouse.ai/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
export LONGHOUSE_PASSWORD_HASH="$(longhouse-server hash-password)"
export JWT_SECRET="$(openssl rand -hex 32)"
export INTERNAL_API_SECRET="$(openssl rand -hex 32)"
longhouse-server serve --host 0.0.0.0
```

Put those variables in the environment file of whatever service manager runs the process (systemd, launchd, or a container). The Rust CLI does not install a boot service itself. The installed wrapper serves the bundled web UI and defaults `LONGHOUSE_DATA_DIR` to `~/.longhouse/data`; pass `--data-dir` or `--database` to choose another path.

Open your server address in a browser and sign in. On each dev machine, replace `https://longhouse.example.com` with that address and run these commands in the same terminal.

```bash
curl -fsSL https://get.longhouse.ai/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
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

Once the machine appears online, run `longhouse machine scope` on it to see how many sessions are outside your selection. To include a project, run `longhouse machine scope --project ~/git/app` with its actual path. Check the timeline for a conversation you recognize. Search for a distinctive phrase and open the result.

Binding beyond localhost without auth is refused: `longhouse-server serve` exits and prints what password setting is missing. Set `LONGHOUSE_PASSWORD` or `LONGHOUSE_PASSWORD_HASH` before binding. If a trusted reverse proxy already authenticates requests, pass `--allow-public-no-auth`. For TLS, put Caddy in front (`reverse_proxy 127.0.0.1:8080` is the whole config).

### Over Tailscale (no https)

If the box and your machines share a tailnet, skip the domain and proxy. Native clients, the macOS app, and the iPhone app accept plain `http://` to a Tailscale address (`100.x.y.z`, an `fd7a:115c:a1e0::` address, or a `*.ts.net` name).

```bash
LONGHOUSE_PASSWORD='choose-a-strong-password' longhouse-server serve --host 0.0.0.0   # on the box
longhouse auth --url http://100.x.y.z:8080             # on each dev machine (or http://my-box.your-tailnet.ts.net:8080)
longhouse machine repair --repair-service
```

Other plain `http://` is refused. A LAN address (`192.168.x`, `10.x`, `172.16-31.x`, `*.local`) works only after you opt in with `longhouse auth --url http://192.168.1.20:8080 --allow-insecure-http` or `LONGHOUSE_ALLOW_INSECURE_HTTP=1`; the opt-in is stored with the address and warns on every use. When you open the Runtime Host itself over plain http on a LAN address, the connect commands on its Machines and Devices pages already include `LONGHOUSE_ALLOW_INSECURE_HTTP=1` and say so. A public address needs `https://`.

## Upgrade and repair

To upgrade the Runtime Host, use the installer and version from the same [release](https://github.com/cipher982/longhouse/releases) as in the self-host example. Restart the server under your service manager and check `longhouse-server version`. On machines connected to a hosted workspace, run the stable installer again.

```bash
curl -fsSL https://get.longhouse.ai/install.sh | bash
longhouse local-health --json                           # diagnose
longhouse machine repair                                # restart a configured machine
longhouse machine repair --repair-service               # install or repair its native service
```

`longhouse --help` lists the device commands and `longhouse-server --help` the Runtime Host ones.

## Telemetry

The shell installer and the first `longhouse-server serve` send anonymous install events to `control.longhouse.ai`: the installer reports that it started, how far it got and whether it worked; `serve` reports its first start once. Each event carries the event name, Longhouse version, OS, CPU type and a random install id; installer events add the shell and libc names. They never carry prompts, paths, secrets or session contents, and each prints a line saying so before it sends. Turn it off with `LONGHOUSE_TELEMETRY=0` or `DO_NOT_TRACK=1`; CI runs send nothing.

## Status

Pre-release and under active development. Providers with archive and managed control paths: Claude Code, Codex, Cursor, OpenCode, Antigravity, Pi, and OMP. Grok Build has the archive path only. The iOS client (`ios/`) handles APNs push when a session needs you; the beta is on TestFlight: <https://testflight.apple.com/join/CmEd5kY7>. Release process: [`RELEASE.md`](RELEASE.md).

Built by [David W. Rose](https://drose.io/) ([cipher982](https://github.com/cipher982)). Apache-2.0. See [`EDITIONS.md`](EDITIONS.md) for the open-core boundary, [`SECURITY.md`](SECURITY.md) to report a vulnerability, and [`TRADEMARKS.md`](TRADEMARKS.md) for name use.

## Development

```bash
git clone https://github.com/cipher982/longhouse.git
cd longhouse
make dev-demo   # disposable local Runtime Host with seeded demo data and the web UI; no account needed
make test       # backend unit tests
```

`make dev` runs the web UI with hot reload against a Runtime Host this machine is already connected to with `longhouse auth`.

[`CONTRIBUTING.md`](CONTRIBUTING.md) covers setup, test tiers, codegen, and the code map. This repository does not take outside pull requests or issues; write to <support@longhouse.ai>.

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
    "cd {{WORKDIR}} && AUTH_DISABLED=0 LONGHOUSE_PASSWORD=synthetic-onboarding HOME={{WORKDIR}}/.qa-home LONGHOUSE_DATA_DIR={{WORKDIR}}/.qa-home/.longhouse FRONTEND_DIST_DIR={{WORKDIR}}/web/dist LONGHOUSE_BUILD_IDENTITY={{WORKDIR}}/server/zerg/build_identity.json LONGHOUSE_EMBEDDING_PROJECTOR_DISABLED=1 setsid {{WORKDIR}}/runtime-host/target/debug/longhouse-server serve --host 127.0.0.1 --port 8080 --database {{WORKDIR}}/.qa-home/.longhouse/longhouse.db > {{WORKDIR}}/.qa-home/server.log 2>&1 < /dev/null & echo $! > {{WORKDIR}}/.qa-home/server.pid",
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

import { Link } from "react-router";
import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { getLaunchProviderSupportList } from "@/shared/lib/providers";
import { CodeBlock } from "./CodeBlock";
import { DocsTable } from "./DocsTable";

const LAUNCH_PROVIDERS = getLaunchProviderSupportList();

function yesNo(value: boolean) {
  return value ? "Yes" : "No";
}

export default function CLIReferencePage() {
  usePageMeta({
    title: "CLI Reference - Longhouse Docs",
    description: "What the longhouse and longhouse-server commands actually do.",
  });

  return (
    <>
      <h1>CLI Reference</h1>
      <p className="docs-subtitle">
        The <Link to="/docs/quickstart#self-host">self-host installer</Link> provides three commands. <code>longhouse</code>{" "}
        is the native device CLI: it pairs the machine, launches managed provider
        sessions, and reports local health. <code>longhouse-server</code> runs
        and inspects the Runtime Host. <code>longhouse-engine</code> is the
        agent process behind the device CLI.
      </p>
      <div className="docs-callout">
        <p>
          Each binary prints its own list. <code>longhouse --help</code> and{" "}
          <code>longhouse-server --help</code> are the authority if this page
          ever drifts.
        </p>
      </div>

      <h2>Device CLI (<code>longhouse</code>)</h2>

      <h3>longhouse setup</h3>
      <p>
        Run in a terminal to select projects, approve the machine and start sync.
        Without an address, setup runs a password-protected local server in that terminal.
        It stores a password hash under <code>~/.longhouse/data</code>. Run it again to
        reuse your settings. Add <code>--choose</code> to change projects or <code>--foreground</code> to run sync in this terminal. With <code>--url</code>, it connects to an existing server.
        Sync uses launchd or systemd when available. Otherwise it runs until you close the terminal.
      </p>
      <CodeBlock title="local server">{`longhouse setup`}</CodeBlock>
      <CodeBlock title="existing server">{`longhouse setup --url https://your-server.example`}</CodeBlock>

      <h3>Managed provider sessions</h3>
      <p>
        Each of these launches the provider&apos;s own CLI in your terminal
        while Longhouse owns the control path, so the session stays reachable
        from the browser and the API after you walk away.
      </p>
      <CodeBlock title="terminal">
        {`longhouse claude
longhouse codex
longhouse cursor
longhouse opencode
longhouse pi --prompt "summarize the failing test"
longhouse omp
longhouse antigravity`}
      </CodeBlock>
      <p>
        What each one can do afterwards is not uniform. The table below is
        generated from <code>schemas/managed_providers.yml</code>, the contract
        that also drives the runtime, so it cannot quietly disagree with the
        product.
      </p>
      <DocsTable variant="matrix">
      <table>
        <thead>
          <tr>
            <th>Provider</th>
            <th>Command</th>
            <th>Send</th>
            <th>Interrupt</th>
            <th>Mid-turn steer</th>
            <th>Resume</th>
          </tr>
        </thead>
        <tbody>
          {LAUNCH_PROVIDERS.map((provider) => (
            <tr key={provider.id}>
              <td>{provider.marketingName}</td>
              <td>
                {provider.nativeLaunchCommand ? (
                  <code>{provider.nativeLaunchCommand}</code>
                ) : (
                  "none"
                )}
              </td>
              <td>{yesNo(provider.launchAndSend)}</td>
              <td>{yesNo(provider.interrupt)}</td>
              <td>{yesNo(provider.steerMidTurn)}</td>
              <td>{yesNo(provider.resume)}</td>
            </tr>
          ))}
        </tbody>
      </table>
      </DocsTable>
      <p>
        Bare <code>claude</code>, <code>codex</code>, <code>cursor-agent</code>,{" "}
        <code>opencode</code>, <code>pi</code>, <code>omp</code>,{" "}
        <code>agy</code>, and <code>grok</code> runs still import into the
        timeline. They stay Shadow
        sessions: searchable and observable, with no control path, because
        Longhouse never owned one.
      </p>
      <p>
        Codex and OpenCode also take <code>attach</code> and <code>stop</code>{" "}
        subcommands, which reattach to or shut down a running managed session.
        Claude and Cursor take <code>configure</code>, which installs their
        native Longhouse hooks.
      </p>

      <h3>longhouse auth</h3>
      <p>
        Store the device credential this machine uses for every other native
        command. Without a token in the environment it opens the Runtime Host
        in a browser to approve this machine. The URL defaults to the one
        stored on this machine, which the installer writes from{" "}
        <code>LONGHOUSE_URL</code>.
      </p>
      <CodeBlock title="terminal">
        {`longhouse auth
longhouse auth --url https://you.longhouse.ai
LONGHOUSE_DEVICE_TOKEN="..." longhouse auth --url https://you.longhouse.ai
longhouse auth --url http://192.168.1.20:8080 --allow-insecure-http
longhouse auth --clear`}
      </CodeBlock>
      <p>
        Plain <code>http://</code> is accepted only for loopback and Tailscale
        addresses. A LAN address needs <code>--allow-insecure-http</code> (or{" "}
        <code>LONGHOUSE_ALLOW_INSECURE_HTTP=1</code>), which is stored with that
        address and warns on every use; any other address needs{" "}
        <code>https://</code>. Every native client follows the same rule, as do the{" "}
        <code>longhouse-server</code> commands that send the device token.
      </p>
      <p>
        <code>--clear</code> disconnects the machine: it revokes this
        machine&apos;s device token on the Runtime Host, then deletes the stored
        credentials. If the Runtime Host cannot be reached the credentials are
        kept so you can retry; <code>--clear --local-only</code> deletes them
        anyway and leaves the token to be revoked under Settings → Devices.
      </p>

      <h3>longhouse machine</h3>
      <p>Install, repair, or restart the native Machine Agent service.</p>
      <CodeBlock title="terminal">
        {`longhouse machine repair
longhouse machine repair --dry-run
longhouse machine repair --repair-service`}
      </CodeBlock>

      <h3>longhouse machine scope</h3>
      <p>
        Choose which sessions the Machine Agent may upload. On a Mac, use{" "}
        <strong>Choose projects</strong> in the menu bar instead; setting a date here
        replaces that choice. A computer connected from the command line syncs only
        sessions that start from then on until you choose. Hosted imports stop when the original
        session data reaches 40% of the storage limit (2.5 GiB on a fresh 6.25 GiB
        workspace). Older sessions stay on your computer. Old transcripts can hold
        code and secrets from any project you ever ran an agent in. With a date,
        sessions you start later always upload, whatever their folder. Changing the scope later
        backfills whatever became eligible.
      </p>
      <CodeBlock title="terminal">
        {`longhouse machine scope                      # show the scope and what it leaves out
longhouse machine scope --since now          # only new sessions (the default)
longhouse machine scope --since 2026-09-01   # sessions started on or after a date
longhouse machine scope --since all          # everything on this computer, newest first
longhouse machine scope --project ~/git/app  # also the full history of a folder
longhouse machine scope --no-projects        # drop the per-folder opt-ins
longhouse machine scope --account ~/.claude-work  # also a second Claude or Codex account
longhouse machine scope --no-accounts        # stop importing second accounts
longhouse machine scope --prompt             # ask (needs a terminal)`}
      </CodeBlock>
      <p>
        A session belongs to a folder when the working directory it recorded is
        that folder or below it (Claude, Codex, OpenCode, Pi, OMP, Cursor and
        Grok Build record one; Antigravity history is covered by the date rule
        only).
        A session&apos;s start is its file&apos;s creation time (last
        modification where the file system keeps none), or the session&apos;s
        own first timestamp when that is earlier. Narrowing the scope stops
        further imports; sessions already uploaded stay on your Runtime Host.
      </p>
      <p>
        A second account is the folder you point{" "}
        <code>CLAUDE_CONFIG_DIR</code> or <code>CODEX_HOME</code> at. Longhouse
        lists the ones it finds and imports none of them, even with{" "}
        <code>--since all</code>, until you name one with{" "}
        <code>--account</code>.
      </p>

      <h3>longhouse uninstall</h3>
      <p>
        Remove Longhouse from this computer: revoke this machine&apos;s device
        token on the Runtime Host, stop and remove the Machine Agent service,
        remove the hooks Longhouse added to Claude Code and Cursor, and delete
        the binaries (and <code>Longhouse.app</code> on a Mac). It stops before
        removing anything if the token cannot be revoked.
      </p>
      <CodeBlock title="terminal">
        {`longhouse uninstall --dry-run   # list what would be removed
longhouse uninstall             # asks first; --yes skips the question
longhouse uninstall --purge     # also delete local state under ~/.longhouse
longhouse uninstall --local-only  # do not revoke the token on the Runtime Host
longhouse uninstall --keep-app    # leave Longhouse.app in place (macOS)`}
      </CodeBlock>
      <p>
        Sessions already uploaded stay in your Runtime Host&apos;s archive until
        you delete them there. To cut off a machine you cannot reach, use{" "}
        <strong>Settings → Devices → Revoke</strong> on the Runtime Host.
      </p>

      <h3>longhouse local-health</h3>
      <p>
        The same snapshot the macOS menu bar shows: whether the machine is
        paired, whether the agent is running, and what it can see.
      </p>
      <CodeBlock title="terminal">
        {`longhouse local-health --json`}
      </CodeBlock>

      <h3>longhouse shipping</h3>
      <p>
        Inspect or discard the evidence retained for uploads that could not be
        shipped. <code>inspect</code> lists blocked and queued uploads;{" "}
        <code>--all</code> lists every active source. <code>discard</code> does
        nothing without <code>--confirm</code>; it reports what it would remove.
      </p>
      <CodeBlock title="terminal">
        {`longhouse shipping inspect
longhouse shipping inspect --all --json
longhouse shipping discard --source-epoch EPOCH --confirm`}
      </CodeBlock>

      <h3>longhouse build-identity / verify-pair</h3>
      <p>
        The device CLI and the engine ship as a pair built from one commit.
        These print that identity and check the pairing held through install.
      </p>
      <CodeBlock title="terminal">
        {`longhouse build-identity --json
longhouse verify-pair`}
      </CodeBlock>

      <h2>Runtime Host (<code>longhouse-server</code>)</h2>
      <p>
        The installer wraps this binary with the archive&apos;s web UI, config,
        and normalizer paths, and defaults its data directory to{" "}
        <code>~/.longhouse/data</code>.
      </p>

      <h3>longhouse-server serve</h3>
      <p>Start the Runtime Host.</p>
      <CodeBlock title="terminal">
        {`longhouse-server serve                       # localhost:8080
longhouse-server serve --port 9090          # custom port
longhouse-server serve --host 0.0.0.0       # public bind; needs a password
longhouse-server serve --demo               # seeded demo, no auth on loopback
longhouse-server serve --demo-fresh         # rebuild the sample database first`}
      </CodeBlock>
      <p>
        A normal <code>serve</code> needs <code>LONGHOUSE_PASSWORD</code> or{" "}
        <code>LONGHOUSE_PASSWORD_HASH</code>. A public bind with auth off is
        refused unless you also pass <code>--allow-public-no-auth</code>. See{" "}
        <Link to="/docs/configuration">Configuration</Link>.
      </p>

      <h3>longhouse-server onboard</h3>
      <p>
        Initialize the data directory, <code>server.json</code>, and catalog
        database. It does not start a server or import history; start it next
        with <code>longhouse-server serve</code>.
      </p>
      <CodeBlock title="terminal">
        {`longhouse-server onboard
longhouse-server onboard --data-dir /srv/longhouse --non-interactive`}
      </CodeBlock>

      <h3>longhouse-server embedd</h3>
      <p>
        Run the standalone local embedding daemon, for deployments that serve
        one embedder over a Unix socket or HTTP instead of loading ONNX inside
        each server process.
      </p>
      <CodeBlock title="terminal">
        {`longhouse-server embedd --socket-path /run/longhouse-embedd/embedd.sock --socket-mode 0666
longhouse-server embedd --port 8090`}
      </CodeBlock>

      <h3>longhouse-server status / config / version</h3>
      <CodeBlock title="terminal">
        {`longhouse-server status --json
longhouse-server config show --json
longhouse-server version --json`}
      </CodeBlock>

      <h3>longhouse-server hash-password</h3>
      <p>
        Hash a password for <code>LONGHOUSE_PASSWORD_HASH</code>. The output is
        <code>pbkdf2_sha256$...</code>.
      </p>
      <CodeBlock title="terminal">
        {`longhouse-server hash-password
longhouse-server hash-password --iterations 600000`}
      </CodeBlock>

      <h3>longhouse-server migrate / db / archive</h3>
      <p>
        Schema migration, SQLite diagnostics and backups, and Storage-v2 archive
        inspection. <code>db doctor</code> checks SQLite, schema state, file
        sizes, and table counts.
      </p>
      <CodeBlock title="terminal">
        {`longhouse-server migrate --json
longhouse-server db sqlite-check
longhouse-server db doctor --json
longhouse-server db backup /backups/longhouse.db
longhouse-server db verify /backups/longhouse.db
longhouse-server archive status --json
longhouse-server storage-migrate status --json`}
      </CodeBlock>

      <p>
        To upgrade a self-hosted server, use the installer for the{" "}
        <a href="https://github.com/cipher982/longhouse/releases">release</a>{" "}
        you want. Run <code>longhouse verify-pair</code> and restart the server.
        Check <code>longhouse-server version</code> for the installed version.
      </p>

      <h2>Listing what is running</h2>
      <p>
        There is no <code>wall</code> subcommand on either binary. The wall is a
        query on the Machine API and the browser view over it; see{" "}
        <Link to="/docs/api">Machine API</Link>.
      </p>
      <CodeBlock title="terminal">
        {`curl "http://localhost:8080/api/agents/sessions/wall?project=longhouse&days=7"`}
      </CodeBlock>

      <h2>Common flags</h2>
      <DocsTable variant="cards">
      <table>
        <thead>
          <tr>
            <th>Flag</th>
            <th>Where</th>
            <th>Description</th>
          </tr>
        </thead>
        <tbody>
          <tr>
            <td><code>--json</code></td>
            <td data-label="Where">Runtime Host inspection commands</td>
            <td data-label="Description">Machine-readable JSON instead of formatted output</td>
          </tr>
          <tr>
            <td><code>--data-dir</code></td>
            <td data-label="Where"><code>serve</code>, <code>onboard</code>, <code>status</code>, <code>config show</code>, <code>db</code></td>
            <td data-label="Description">Persistent data directory override</td>
          </tr>
          <tr>
            <td><code>--database</code></td>
            <td data-label="Where"><code>serve</code>, <code>status</code>, <code>config show</code>, <code>db</code></td>
            <td data-label="Description">SQLite catalog path override</td>
          </tr>
          <tr>
            <td><code>--objects-root</code></td>
            <td data-label="Where"><code>serve</code>, <code>archive</code>, <code>db</code></td>
            <td data-label="Description">Storage-v2 object root override</td>
          </tr>
          <tr>
            <td><code>--host</code> / <code>--port</code> / <code>--bind</code></td>
            <td data-label="Where"><code>serve</code></td>
            <td data-label="Description">Bind address and port; <code>--bind</code> wins</td>
          </tr>
          <tr>
            <td><code>--socket-path</code> / <code>--socket-mode</code></td>
            <td data-label="Where"><code>embedd</code></td>
            <td data-label="Description">Unix socket path and permissions for the embedder daemon</td>
          </tr>
        </tbody>
      </table>
      </DocsTable>
    </>
  );
}

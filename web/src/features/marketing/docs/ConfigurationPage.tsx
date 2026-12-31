import { Link } from "react-router";
import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { CodeBlock } from "./CodeBlock";
import { DocsTable } from "./DocsTable";

export default function ConfigurationPage() {
  usePageMeta({
    title: "Configuration - Longhouse Docs",
    description: "Auth, ports, data location, and environment variables.",
  });

  return (
    <>
      <h1>Configuration</h1>
      <p className="docs-subtitle">
        The installer puts the Runtime Host and the native device commands in
        place. These options matter when you bind beyond localhost, protect a
        server with a password, or run on a shared machine.
      </p>

      <h2>Authentication</h2>
      <p>
        For a local sample timeline with no account, run{" "}
        <code>longhouse-server serve --demo</code>. Demo mode disables auth on
        loopback only. A normal <code>serve</code> needs a password:
      </p>
      <CodeBlock title="terminal">
        {`LONGHOUSE_PASSWORD=your-password longhouse-server serve`}
      </CodeBlock>
      <p>
        Use a pre-hashed password so the raw value never sits in the
        environment. <code>hash-password</code> prints a{" "}
        <code>pbkdf2_sha256</code> hash. If your version shows no prompt, press
        Ctrl-C and use piped input from your password manager. Older versions
        echo what you type and wait for the end of input.
      </p>
      <CodeBlock title="terminal">
        {`export LONGHOUSE_PASSWORD_HASH="$(longhouse-server hash-password)"
longhouse-server serve --host 0.0.0.0`}
      </CodeBlock>
      <p>
        What it prints is{" "}
        <code>pbkdf2_sha256$&lt;iterations&gt;$&lt;salt&gt;$&lt;derived&gt;</code>.
        The Rust Runtime Host accepts that format. Argon2 and bcrypt hashes are
        rejected.
      </p>
      <div className="docs-callout">
        <p>
          <strong>A public bind without auth is refused, not warned about.</strong>{" "}
          If you pass <code>--host 0.0.0.0</code> or <code>--host ::</code> with
          no password configured, <code>longhouse-server serve</code> prints
          what to set and exits non-zero. Pass{" "}
          <code>--allow-public-no-auth</code> only when something in front of
          it, such as a reverse proxy that authenticates, already does the job.
        </p>
      </div>

      <h2>Host and port</h2>
      <p>
        The Runtime Host binds to <code>127.0.0.1:8080</code> by default. The
        flags and their matching environment variables change the bind:
      </p>
      <CodeBlock title="terminal">
        {`longhouse-server serve --port 9090
longhouse-server serve --host 0.0.0.0 --port 80
longhouse-server serve --bind 127.0.0.1:9090   # overrides --host and --port`}
      </CodeBlock>
      <p>
        <code>LONGHOUSE_SERVER_HOST</code> and{" "}
        <code>LONGHOUSE_RUNTIME_PORT</code> are the environment equivalents of{" "}
        <code>--host</code> and <code>--port</code>.
      </p>

      <h2>Data location</h2>
      <p>
        The installed wrapper sets <code>LONGHOUSE_DATA_DIR</code> to{" "}
        <code>~/.longhouse/data</code>. The SQLite catalog is{" "}
        <code>longhouse.db</code> inside that directory. Override the directory,
        the database, or the object store directly:
      </p>
      <CodeBlock title="terminal">
        {`LONGHOUSE_DATA_DIR=/srv/longhouse longhouse-server serve
longhouse-server serve --data-dir /srv/longhouse
longhouse-server serve --database /srv/longhouse/longhouse.db
DATABASE_URL=sqlite:////srv/longhouse/longhouse.db longhouse-server serve`}
      </CodeBlock>

      <h2>Local embeddings</h2>
      <p>
        Lexical search works as soon as the server starts. Dense recall is
        optional and needs the pinned ONNX embedding model and the ONNX Runtime
        shared library, which the installer archive does not bundle. Point the
        server at them with <code>LONGHOUSE_EMBED_MODEL_DIR</code> and{" "}
        <code>ORT_DYLIB_PATH</code>. Set{" "}
        <code>LONGHOUSE_EMBEDDINGS_ENABLED=1</code> and restart the server.
        If you run a separate search daemon, set the same variable there and
        restart it too.
      </p>

      <h2>Environment variables</h2>
      <DocsTable variant="cards">
      <table>
        <thead>
          <tr>
            <th>Variable</th>
            <th>Default</th>
            <th>Description</th>
          </tr>
        </thead>
        <tbody>
          <tr>
            <td><code>LONGHOUSE_PASSWORD</code></td>
            <td data-label="Default">(none)</td>
            <td data-label="Description">Plaintext password for browser auth</td>
          </tr>
          <tr>
            <td><code>LONGHOUSE_PASSWORD_HASH</code></td>
            <td data-label="Default">(none)</td>
            <td data-label="Description">
              Pre-hashed password. <code>hash-password</code> emits
              pbkdf2_sha256
            </td>
          </tr>
          <tr>
            <td><code>LONGHOUSE_DATA_DIR</code></td>
            <td data-label="Default">wrapper: <code>~/.longhouse/data</code></td>
            <td data-label="Description">Persistent data directory</td>
          </tr>
          <tr>
            <td><code>LONGHOUSE_CATALOG_DATABASE</code></td>
            <td data-label="Default"><code>&lt;data-dir&gt;/longhouse.db</code></td>
            <td data-label="Description">SQLite catalog path</td>
          </tr>
          <tr>
            <td><code>DATABASE_URL</code></td>
            <td data-label="Default">(none)</td>
            <td data-label="Description">SQLite database URL, <code>sqlite:///...</code></td>
          </tr>
          <tr>
            <td><code>AUTH_DISABLED</code></td>
            <td data-label="Default">(unset)</td>
            <td data-label="Description">
              Turns auth off. <code>serve --demo</code> sets it only for a
              loopback demo; a public bind is refused without{" "}
              <code>--allow-public-no-auth</code>
            </td>
          </tr>
          <tr>
            <td><code>LONGHOUSE_SERVER_HOST</code> / <code>LONGHOUSE_RUNTIME_PORT</code></td>
            <td data-label="Default"><code>127.0.0.1</code> / <code>8080</code></td>
            <td data-label="Description">Bind address and port; <code>--bind</code> overrides both</td>
          </tr>
          <tr>
            <td><code>MODELS_CONFIG_PATH</code></td>
            <td data-label="Default"><code>&lt;archive&gt;/config/models.json</code></td>
            <td data-label="Description">Model catalog read by the Runtime Host</td>
          </tr>
          <tr>
            <td><code>LONGHOUSE_EMBEDDINGS_ENABLED</code></td>
            <td data-label="Default"><code>0</code></td>
            <td data-label="Description">Set to <code>1</code> to index and search conversations by meaning</td>
          </tr>
          <tr>
            <td><code>LONGHOUSE_EMBED_MODEL_DIR</code></td>
            <td data-label="Default">(none)</td>
            <td data-label="Description">Directory holding <code>model_fp16.onnx</code> and <code>tokenizer.json</code></td>
          </tr>
          <tr>
            <td><code>ORT_DYLIB_PATH</code></td>
            <td data-label="Default">(system loader)</td>
            <td data-label="Description">ONNX Runtime shared library for dense recall</td>
          </tr>
          <tr>
            <td><code>FRONTEND_DIST_DIR</code></td>
            <td data-label="Default"><code>&lt;archive&gt;/web/dist</code></td>
            <td data-label="Description">Built web UI served by the Runtime Host</td>
          </tr>
          <tr>
            <td><code>LONGHOUSE_URL</code></td>
            <td data-label="Default">(none)</td>
            <td data-label="Description">Runtime Host address the installer stores for <code>longhouse auth</code></td>
          </tr>
          <tr>
            <td><code>LONGHOUSE_DEVICE_TOKEN</code></td>
            <td data-label="Default">(none)</td>
            <td data-label="Description">Device token read by <code>longhouse auth</code></td>
          </tr>
          <tr>
            <td><code>LONGHOUSE_IMPORT_SCOPE</code></td>
            <td data-label="Default">(asks)</td>
            <td data-label="Description">
              Read by the installer: <code>now</code>, <code>all</code>, or a
              date such as <code>2026-09-01</code> answers what history to
              import without a prompt
            </td>
          </tr>
          <tr>
            <td><code>LONGHOUSE_ALLOW_INSECURE_HTTP</code></td>
            <td data-label="Default">(unset)</td>
            <td data-label="Description">
              Set to <code>1</code> to let native clients use plain http to a
              LAN address. Tailscale and loopback never need it
            </td>
          </tr>
          <tr>
            <td><code>LONGHOUSE_COOKIE_SECURE</code></td>
            <td data-label="Default">(unset)</td>
            <td data-label="Description">
              Set to <code>1</code> to force <code>Secure</code> auth cookies
              when a TLS proxy reports every request as https
            </td>
          </tr>
        </tbody>
      </table>
      </DocsTable>

      <h2>Machine name</h2>
      <p>
        A machine is named by its device token. A token created on the Devices
        page carries the name you gave it, and <code>longhouse auth</code>{" "}
        stores that name; browser approval names the token after this
        machine&apos;s hostname, or after <code>--device</code> when you pass it:
      </p>
      <CodeBlock title="terminal">{`longhouse auth --url https://you.longhouse.ai --device my-vps`}</CodeBlock>
      <p>
        With an existing token, <code>--device</code> must match the
        token&apos;s own name; <code>longhouse auth</code> refuses a different
        one rather than store a pair the Runtime Host would reject. To rename a
        machine, connect it with a token of the new name, then restart the
        Machine Agent with <code>longhouse machine repair --repair-service</code>.
      </p>

      <h2>Running on a server</h2>
      <p>
        For an always-on machine (VPS, Mac mini, homelab), put the secrets in
        the environment file your service manager reads, then start the server:
      </p>
      <CodeBlock title="terminal">
        {`export LONGHOUSE_PASSWORD_HASH="$(longhouse-server hash-password)"
export JWT_SECRET=$(openssl rand -hex 32)
export INTERNAL_API_SECRET=$(openssl rand -hex 32)

longhouse-server serve --host 0.0.0.0`}
      </CodeBlock>
      <p>
        Put a reverse proxy (nginx, Caddy) in front for TLS:{" "}
        <code>reverse_proxy 127.0.0.1:8080</code> is the whole Caddy config. The
        hosted plan handles all of this if you prefer not to run
        infrastructure.
      </p>
      <p>
        Without TLS, native clients accept plain <code>http://</code> to
        loopback and Tailscale addresses, and to a LAN address only after an
        opt-in (see <Link to="/docs/quickstart">Quick Start</Link>). Browser
        login also works over plain http: auth cookies are marked{" "}
        <code>Secure</code> only for requests that arrive over https.
      </p>
    </>
  );
}

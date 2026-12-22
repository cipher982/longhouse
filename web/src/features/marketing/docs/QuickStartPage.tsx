import { Link } from "react-router";
import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { CodeBlock } from "./CodeBlock";
import { BILLING_URL, SIGNUP_URL } from "../landing/links";

export default function QuickStartPage() {
  usePageMeta({
    title: "Quick Start - Longhouse Docs",
    description: "Connect a machine to Longhouse, import your history and find your first session.",
  });

  return (
    <>
      <h1>Quick Start</h1>
      <p className="docs-subtitle">
        Install Longhouse, open it, and find one of your own sessions. That is
        the first proof it is already useful on this machine.
      </p>

      <h2>0. Get a Longhouse address</h2>
      <p>
        <a href={SIGNUP_URL}>Sign up for free</a>, verify your email and launch your
        workspace at <code>yourname.longhouse.ai</code>. Then skip to step 1.
        After you see your first session, you can stay free during the alpha or
        open <a href={BILLING_URL}>Plan and billing</a> and choose <strong>Switch to paid</strong>.
        Hosted costs $20 a month from the day you subscribe. You keep the same workspace.
      </p>
      <h3 id="self-host">Try the Runtime Host on Linux or macOS</h3>
      <p>
        This example uses the signed 0.1.105 release candidate. It includes
        the Rust server, the web app and both device commands. If you already
        have a hosted workspace, skip to step 1.
      </p>
      <CodeBlock title="terminal">
        {`curl -fsSL 'https://control.longhouse.ai/install.sh?ref=v0.1.105' | LONGHOUSE_INSTALL_VERSION=0.1.105 bash
export PATH="$HOME/.local/bin:$PATH"
longhouse-server serve --demo`}
      </CodeBlock>
      <p>
        Open <code>http://127.0.0.1:8080</code> to browse sample sessions.
        The demo accepts connections only on this machine and needs no sign-in.
        Press Ctrl-C to stop it. To use your own history, set a password and
        start the server as described in <Link to="/docs/configuration">Configuration</Link>.
      </p>

      <h3>Your own always-on box, over Tailscale</h3>
      <p>
        If the box and your laptop share a tailnet, you do not need a domain or
        https. Tailscale already encrypts the link, so native clients accept
        plain <code>http://</code> to a Tailscale address (<code>100.x.y.z</code>,
        an <code>fd7a:115c:a1e0::</code> address, or a <code>*.ts.net</code>{" "}
        name). Start a password-protected Runtime Host on the box, as described
        in <Link to="/docs/configuration">Configuration</Link>:
      </p>
      <CodeBlock title="on the always-on box">
        {`LONGHOUSE_PASSWORD='choose-a-strong-password' longhouse-server serve --host 0.0.0.0`}
      </CodeBlock>
      <CodeBlock title="on each dev machine">
        {`longhouse auth --url http://100.x.y.z:8080     # or http://my-box.your-tailnet.ts.net:8080
longhouse machine repair --repair-service`}
      </CodeBlock>
      <p>
        The macOS app and the iPhone app follow the same rule. A plain LAN
        address (<code>192.168.x</code>, <code>10.x</code>, <code>172.16-31.x</code>,{" "}
        <code>*.local</code>) is refused unless you opt in with{" "}
        <code>--allow-insecure-http</code> (or{" "}
        <code>LONGHOUSE_ALLOW_INSECURE_HTTP=1</code>; in the iPhone app, the
        switch in the server settings). The choice is remembered with the
        address and every use warns, because the device token and every
        transcript then cross that network unencrypted. Any other address needs{" "}
        <code>https://</code>.
      </p>

      <h2>1. Connect a machine</h2>
      <p>
        Run this on the machine where you use Claude Code, Codex, or another
        coding agent (Apple silicon Mac, Linux or WSL), with your Longhouse address in
        place of the example. An empty timeline shows this line with its own
        address filled in.
      </p>
      <p>
        On Linux and Windows with WSL, the background service needs a systemd user session.
        Browser approval needs a local display and <code>xdg-open</code>. If you connect over
        SSH or have no browser there, open Settings → Devices in your workspace, create a
        server command and run it on that computer. Without systemd, keep
        {" "}<code>longhouse-engine connect</code> running after pairing.
      </p>
      <p>
        <strong>Before you connect, decide what to upload.</strong> Old transcripts
        can contain code and secrets. Enter <code>2</code> at the import prompt
        to sync only new sessions. Pressing Enter selects all history, newest first.
        A fresh install without an interactive terminal also selects all history
        unless you set <code>LONGHOUSE_IMPORT_SCOPE=now</code> for the installer.
      </p>
      <CodeBlock title="terminal">
        {`curl -fsSL https://get.longhouse.ai/install.sh | LONGHOUSE_URL=https://you.longhouse.ai bash`}
      </CodeBlock>
      <p>
        It installs Longhouse (on a Mac, also <code>Longhouse.app</code>), opens
        your Longhouse in the browser to approve the machine, and starts its
        Machine Agent. No Python runtime and no sudo needed.
      </p>
      <p>
        No browser on that machine, such as a server over SSH? In{" "}
        <strong>Settings → Devices</strong>, create a token; the page gives you
        one line that connects the server without a browser.
      </p>

      <h2>2. Finish later</h2>
      <p>
        If you skipped the approval or installed without an address, open{" "}
        <code>Longhouse.app</code> on a Mac and choose{" "}
        <strong>Sign in to connect this Mac</strong>. Anywhere else:
      </p>
      <CodeBlock title="terminal">
        {`longhouse auth --url https://you.longhouse.ai
longhouse machine repair --repair-service`}
      </CodeBlock>
      <p>
        This laptop setup is the fast proof path. When you want Longhouse to
        stay reachable while the laptop sleeps, move the Runtime Host to a
        machine that stays on and keep the Machine Agent on the dev machine
        where work happens.
      </p>

      <h2>3. Choose what history to import</h2>
      <p>
        Setup asks what to do with sessions your agents already saved on this
        computer. The installer imports <strong>everything, newest first</strong> by default.
        A hosted workspace stops at its import limit, so there is room for the
        sessions you start next, and the rest stays on your computer. Old
        transcripts can hold code and secrets from any project you ever ran an
        agent in, so you can choose only sessions from now on, or a date:
      </p>
      <CodeBlock title="terminal">
        {`longhouse machine scope                        # what is imported, what is left out
longhouse machine scope --since now            # only sessions you start from now on
longhouse machine scope --since 2026-09-01     # sessions since a date
longhouse machine scope --since all            # everything, newest first (the default)`}
      </CodeBlock>
      <p>
        Changing the scope backfills what became eligible; nothing older than
        your choice is uploaded until then. To remove Longhouse from a computer
        (and revoke its token), run <code>longhouse uninstall</code>.
      </p>

      <h2>4. Find a session</h2>
      <p>
        Start a session in Claude Code, Codex, Cursor Agent, OpenCode, Pi, Oh My
        Pi, Antigravity, or Grok Build, then look for it in the timeline or
        search. A session you start after setup appears within seconds.
      </p>
      <div className="docs-callout">
        <p>
          <strong>No sessions yet?</strong> An empty timeline fills when a
          session starts or an import finishes. The installer&apos;s import
          prompt copies history that is already on the machine into the
          timeline.
        </p>
      </div>
      <div className="docs-callout">
        <p>
          <strong>Imported runs are unmanaged.</strong> Longhouse still shows
          them in the timeline, but there is no live control path open. Treat
          bare CLI history as observe-only, then restart the work through
          Longhouse when you want to keep it steerable.
        </p>
      </div>

      <h2>5. Launch a managed session</h2>
      <p>
        Bare provider CLIs are useful for compatibility import, but they are
        not the default path once Longhouse is installed. Start through
        Longhouse when you want a <strong>managed</strong> session to stay
        reachable later:
      </p>
      <CodeBlock title="terminal">
        {`longhouse claude       # Claude Code
longhouse codex        # Codex CLI
longhouse cursor       # Cursor Agent
longhouse opencode     # OpenCode
longhouse pi           # Pi Agent
longhouse omp          # Oh My Pi
longhouse antigravity  # Antigravity CLI`}
      </CodeBlock>
      <p>
        When Longhouse launches the session, it owns the session record and
        local observation path. Longhouse launches these seven agents; what they
        can do after launch differs. Grok Build has no launch command yet, so its
        sessions are search only. Which control actions each provider offers
        is generated from the managed-provider declarations. OpenCode Helm
        supports managed send, interrupt, terminate, pause-answer, and
        active-turn steer that lands at the next step boundary. Antigravity
        Helm offers send, steer, interrupt and terminate through its hook inbox,
        landing at the next invocation boundary rather than instantly, and
        refuses to start if its Longhouse hook is not installed. The{" "}
        <Link to="/docs/integrations">Integrations</Link> page carries the full
        provider detail, generated from the managed-provider declarations.
      </p>
      <div className="docs-callout">
        <p>
          <strong>Managed vs unmanaged.</strong> Both show up in the timeline,
          but managed sessions keep Longhouse ownership of the launch and
          observation path. Launch through <code>longhouse &lt;provider&gt;</code>{" "}
          when you want to redirect a turn that is already running; a bare
          provider run stays observe-only.
        </p>
      </div>

      <h2>6. Troubleshooting</h2>
      <p>
        Most people should not need this on the first run. If the timeline or
        menu bar says something is wrong:
      </p>
      <CodeBlock title="terminal">
        {`longhouse local-health --json
longhouse machine repair
longhouse machine repair --repair-service`}
      </CodeBlock>
      <p>
        On macOS, <code>Longhouse.app</code> and the menu bar show the same
        local health information in ambient form.
      </p>
    </>
  );
}

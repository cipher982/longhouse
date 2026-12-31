import { Link } from "react-router";
import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { CodeBlock } from "./CodeBlock";
import { BETA_CODE, BILLING_URL, MAC_DOWNLOAD_URL, SIGNUP_URL } from "../landing/links";

export default function QuickStartPage() {
  usePageMeta({
    title: "Quick Start - Longhouse Docs",
    description: "Search your past coding agent sessions on your Mac, then sync the projects you choose.",
  });

  return (
    <>
      <h1>Quick Start</h1>
      <p className="docs-subtitle">
        Install Longhouse, open it, and find one of your own sessions. That is
        the first proof it is already useful on this machine.
      </p>

      <h2 id="terminal-demo">Try a search in the terminal</h2>
      <p>
        On Linux or an Apple silicon Mac, try Longhouse without an account or browser.
        This <a href="/try.sh">script</a> downloads the signed server into a temporary
        directory and runs a local demo. It skips the Mac app, personal history and
        installer telemetry.
      </p>
      <CodeBlock title="terminal">{`curl -fsSL https://longhouse.ai/try.sh | bash`}</CodeBlock>
      <p>
        The script searches for <code>sliding-window</code> and prints the sample session
        “Tighten sliding-window rate limiter on auth routes” as JSON. It stops the server
        and removes the temporary directory on exit.
      </p>

      <h2>0. Get a Longhouse address</h2>
      <p>
        <a href={SIGNUP_URL}>Sign up for Hosted</a>, verify your email and choose your
        address at <code>yourname.longhouse.ai</code>. It costs $20 a month, paid at
        checkout. Beta testers can enter code <code>{BETA_CODE}</code> there while seats last
        and pay nothing, with no card. For the free beta, continue only if the total is $0. Then skip to step 1. You can cancel in{" "}
        <a href={BILLING_URL}>Plan and billing</a>.
      </p>
      <h3 id="self-host">Self-host for free</h3>
      <p>
        This installs the server, the web app and the device commands, and on
        a Mac it opens the Mac app. Try the server with sample sessions first. If you already have a hosted workspace, skip
        to step 1.
      </p>
      <CodeBlock title="terminal">
        {`curl -fsSL https://get.longhouse.ai/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
longhouse-server serve --demo`}
      </CodeBlock>
      <p>
        Open <code>http://127.0.0.1:8080</code> to browse sample sessions.
        The demo accepts connections only on this machine and needs no sign-in.
        Press Ctrl-C to stop it. To remove a full install, preview the changes with{" "}
        <code>longhouse uninstall --dry-run</code>, then run <code>longhouse uninstall</code>.
        To use your own history, set a password and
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
        {`curl -fsSL https://get.longhouse.ai/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
longhouse auth --url http://100.x.y.z:8080     # or http://my-box.your-tailnet.ts.net:8080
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

      <h2>1. Install the Mac app</h2>
      <p>
        On the Mac where you use Claude Code, Codex or another coding agent,{" "}
        <a href={MAC_DOWNLOAD_URL}>download Longhouse for Mac</a> (Apple silicon,
        macOS 14 or later), move it to Applications and open it. Select{" "}
        <strong>Look on this Mac</strong> to search your past Claude Code and
        Codex conversations. That needs no account, and nothing leaves your Mac.
      </p>
      <p>Prefer Terminal? This installs the app and opens it on your address:</p>
      <CodeBlock title="terminal">
        {`curl -fsSL https://get.longhouse.ai/install.sh | LONGHOUSE_URL=https://you.longhouse.ai bash`}
      </CodeBlock>

      <h2>2. Connect</h2>
      <p>
        Select <strong>Sync to your phone</strong>, enter your Longhouse address
        and approve the Mac in your browser. Your empty timeline also has an{" "}
        <strong>Open in Longhouse</strong> link that fills in the address.
      </p>

      <h2>3. Choose which projects sync</h2>
      <p>
        The app lists the projects your agents worked in. Nothing is selected for
        you. Transcripts can contain code and secrets, and Longhouse does not
        remove them, so select only projects you are happy to store in your
        workspace.
      </p>
      <ul>
        <li>A project you select syncs from then on. <strong>Include past sessions</strong> adds its history, newest first.</li>
        <li>A project you leave out never uploads, old sessions or new.</li>
        <li>When an agent starts in a new project, the menu bar icon tells you, and it stays on your Mac until you choose it.</li>
        <li>A session you start through Longhouse syncs even in a project you left out. Only that session does.</li>
      </ul>
      <p>
        Change your choice at any time with <strong>Choose projects</strong> in the
        menu bar. Sessions already uploaded stay in your workspace until you
        delete them there. To remove Longhouse from a computer and revoke its
        token, run <code>longhouse uninstall</code>.
      </p>
      <p>
        To connect a Linux computer, or a server you reach over SSH, open{" "}
        <strong>Settings → Devices</strong> and create a server command. It syncs
        new sessions by default. If your timeline is empty, run{" "}
        <Link to="/docs/cli">longhouse machine scope</Link> on that computer to see
        how many older sessions are still local. Check for secrets before uploading
        them. To include one project, replace the path below with its folder.
      </p>

      <CodeBlock title="terminal">{`longhouse machine scope --project ~/git/app`}</CodeBlock>

      <h2>4. Find a session</h2>
      <p>
        Start a session in Claude Code, Codex, Cursor Agent, OpenCode, Pi, Oh My
        Pi, Antigravity, or Grok Build, then look for it in the timeline or
        search. A session you start after setup appears within seconds.
      </p>
      <div className="docs-callout">
        <p>
          <strong>No sessions yet?</strong> An empty timeline fills when a
          session starts in a project you chose, or an import finishes. Check
          your choice with <strong>Choose projects</strong> in the menu bar.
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

import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { getSupportedProviderList } from "@/shared/lib/providers";
import { CodeBlock } from "./CodeBlock";
import { DocsTable } from "./DocsTable";

/**
 * Where the Machine Agent looks for each provider's own history, from
 * engine/src/discovery.rs. Capability claims are NOT here. Those come from the
 * contract via getSupportedProviderList().
 */
const IMPORT_SOURCES: Record<string, { binary: string; paths: string[] }> = {
  claude: { binary: "claude", paths: ["~/.claude/projects/"] },
  codex: { binary: "codex", paths: ["~/.codex/sessions/"] },
  cursor: {
    binary: "cursor-agent",
    paths: ["~/.cursor/chats/", "~/.cursor/projects/", "$XDG_CONFIG_HOME/cursor/chats/"],
  },
  opencode: { binary: "opencode", paths: ["~/.local/share/opencode/"] },
  pi: { binary: "pi", paths: ["~/.pi/agent/sessions/"] },
  omp: { binary: "omp", paths: ["~/.omp/agent/sessions/", "~/.local/share/omp/sessions/"] },
  antigravity: {
    binary: "agy",
    paths: ["~/.gemini/antigravity-cli/brain/", "~/.gemini/antigravity/brain/", "~/.gemini/tmp/"],
  },
  grok: { binary: "grok", paths: ["~/.grok/agent-host/sessions/"] },
};

// The docs describe the eight providers with an entry in IMPORT_SOURCES above.
// A provider added to the contract without docs prose stays off this page
// rather than crashing it (Oh My Pi did, which took /docs/integrations down);
// add its IMPORT_SOURCES entry together with its prose and the count words.
const PROVIDERS = getSupportedProviderList().filter((provider) => provider.id in IMPORT_SOURCES);

function yesNo(value: boolean) {
  return value ? "Yes" : "No";
}

export default function IntegrationsPage() {
  usePageMeta({
    title: "Integrations - Longhouse Docs",
    description:
      "The eight CLI agents Longhouse supports: Claude Code, Codex CLI, Cursor Agent, OpenCode, Pi Agent, Oh My Pi, Antigravity CLI, and Grok Build.",
  });

  return (
    <>
      <h1>Integrations</h1>
      <p className="docs-subtitle">
        Longhouse reads the session files your CLI tools already produce. No
        plugins, no provider-side configuration. Bare CLI runs import as
        unmanaged history; launching through Longhouse creates managed sessions
        and keeps the control path explicit. Import exists so Longhouse is
        useful immediately, but starting through Longhouse is the path we want
        users on.
      </p>

      <h2>Eight supported agents</h2>
      <p>
        Sessions from all eight land in the same timeline. Seven launch through
        the native <code>longhouse</code> CLI, and what they can do after launch
        depends on what each provider&apos;s own CLI exposes. Their rows are
        generated from <code>schemas/managed_providers.yml</code>, the same
        contract the runtime reads. Grok Build is search only: Longhouse syncs
        its sessions but cannot launch or control them yet.
      </p>
      <DocsTable variant="matrix">
      <table>
        <thead>
          <tr>
            <th>Provider</th>
            <th>Launch</th>
            <th>Send</th>
            <th>Interrupt</th>
            <th>Mid-turn steer</th>
            <th>Resume</th>
          </tr>
        </thead>
        <tbody>
          {PROVIDERS.map((provider) => (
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
        Search, session detail, and the raw event stream work the same for every
        row. Those are properties of the archive, not of the control path, so
        they do not vary by provider.
      </p>

      <h2>What gets imported, and from where</h2>
      <p>
        The Machine Agent watches each provider&apos;s own history directory and
        imports what it finds there, whether or not Longhouse launched it.
      </p>
      <DocsTable variant="cards">
      <table>
        <thead>
          <tr>
            <th>Provider</th>
            <th>Bare CLI</th>
            <th>Watched history</th>
          </tr>
        </thead>
        <tbody>
          {PROVIDERS.map((provider) => {
            const source = IMPORT_SOURCES[provider.id];
            return (
              <tr key={provider.id}>
                <td>{provider.marketingName}</td>
                <td data-label="Bare CLI"><code>{source.binary}</code></td>
                <td data-label="Watched history">
                  {source.paths.length === 0 ? (
                    "Managed launches only (no stock history directory)"
                  ) : (
                    source.paths.map((path, index) => (
                      <span key={path}>
                        {index > 0 && ", "}
                        <code>{path}</code>
                      </span>
                    ))
                  )}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
      </DocsTable>
      <p>
        Sessions are deduplicated by provider session ID, so re-importing is
        safe and idempotent. Anything imported this way is a Shadow session:
        searchable and observable, with no control path, because Longhouse never
        owned one.
      </p>

      <h2>Notes per provider</h2>
      <p>
        <strong>Claude Code and Codex CLI</strong> are the deepest paths. Both
        support mid-turn steer, so you can redirect a turn that is already
        running rather than waiting for it to finish.
      </p>
      <CodeBlock title="terminal">
        {`longhouse claude
longhouse codex`}
      </CodeBlock>
      <p>
        <strong>OpenCode</strong> takes send, interrupt, terminate, and
        pause-answer through its permission reply endpoint. Mid-turn steer lands
        at the next step boundary: after the running tool call finishes, before
        the next model call. Pass <code>--model</code> when a session must stay on a
        specific model; Longhouse carries that choice through the initial launch
        and a later cold reattach.
      </p>
      <CodeBlock title="terminal">
        {`longhouse opencode
longhouse opencode --model <provider/model>`}
      </CodeBlock>
      <p>
        <strong>Cursor Agent</strong> runs as a managed Helm session whose
        native runtime owns the PTY, control, permission, and transcript
        lifecycle. Send, interrupt, terminate, mid-turn steer, and reattach
        work; pause-answer does not.
      </p>
      <p>
        <strong>Pi Agent and Oh My Pi</strong> run as managed Helm sessions in
        the provider&apos;s own terminal client. Send, interrupt, terminate,
        mid-turn steer, reattach, and resume work; pause-answer does not. Each
        provider keeps its own credentials, which Longhouse does not probe or
        replace.
      </p>
      <CodeBlock title="terminal">
        {`longhouse pi
longhouse omp`}
      </CodeBlock>
      <p>
        <strong>Antigravity CLI</strong> launches under Longhouse&apos;s hook-inbox
        control path and accepts send, steer, interrupt and terminate. Steer and
        interrupt land at the next invocation boundary, so one long tool call
        delays them; the chips above show what is proven today. It refuses to
        start if its Longhouse hook is not installed rather than opening an
        unmanaged session wearing a managed session id, and send stays gated per
        session on observed hook readiness.
      </p>
      <p>
        <strong>Grok Build</strong> is search only. Longhouse syncs sessions from
        Grok Build 2.x and does not read history from the older Grok CLI.
        Installing Grok Build can also point the <code>cursor-agent</code>{" "}
        command at Grok. If that happens, <code>longhouse cursor</code> stops
        before launch and tells you how to use the Cursor CLI again.
      </p>

      <h2>Import an existing machine</h2>
      <p>
        The native Machine Agent service is installed with{" "}
        <code>longhouse machine repair --repair-service</code> after{" "}
        <code>longhouse auth</code>. It imports only what the machine&apos;s
        import scope allows: on a Mac, the projects you chose; elsewhere, sessions
        that start from then on (see <code>longhouse machine scope</code>). To backfill history that
        predates it, widen the scope; the Machine Agent imports what became
        eligible.
      </p>

      <h2>Use a second Claude or Codex account</h2>
      <p>
        Longhouse reads the default folders, <code>~/.claude</code> and{" "}
        <code>~/.codex</code>. If you keep another account in its own folder
        with <code>CLAUDE_CONFIG_DIR</code> or <code>CODEX_HOME</code>, its
        sessions stay on your computer until you turn it on, so work and
        personal history never mix by accident.{" "}
        <code>longhouse machine scope</code> lists the other accounts it finds.
      </p>
      <CodeBlock title="terminal">
        {`longhouse machine scope --account ~/.claude-work`}
      </CodeBlock>
      <p>
        You can search and read those sessions like any other. To continue one,
        use a terminal: Longhouse runs turns only on the default account, and
        when you try to continue the session in Longhouse it gives you the exact
        command to run instead.
      </p>
    </>
  );
}

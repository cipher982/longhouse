import { Link } from "react-router";
import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { getLaunchProviderSupportList } from "@/shared/lib/providers";
import { CodeBlock } from "./CodeBlock";

const PROVIDERS = getLaunchProviderSupportList();
const STEERABLE = PROVIDERS.filter((p) => p.steerMidTurn);
const INTERRUPTIBLE = PROVIDERS.filter((p) => p.interrupt && !p.steerMidTurn);
const SEND_ONLY = PROVIDERS.filter((p) => p.launchAndSend && !p.interrupt);

function names(providers: typeof PROVIDERS) {
  return providers.map((p) => p.marketingName).join(", ");
}

export default function RemoteControlPage() {
  usePageMeta({
    title: "Control Claude Code and Codex from your phone | Longhouse",
    description: "Start Claude Code or Codex in your terminal, then send the next instruction from a phone browser while the agent runs on your computer.",
  });

  return (
    <>
      <h1>Control Claude Code and Codex from your phone</h1>
      <p className="docs-subtitle">
        Leave your computer awake and connected. Your agent runs there while
        you read its replies and send instructions from your phone.
      </p>
      <h2>Send your first follow-up</h2>
      <p>
        <Link to="/docs/quickstart">Connect your computer to Longhouse</Link>.
        In your project folder, run one of these commands for a CLI you already use.
      </p>
      <CodeBlock title="Claude Code">{`longhouse claude`}</CodeBlock>
      <CodeBlock title="Codex CLI">{`longhouse codex`}</CodeBlock>
      <ol>
        <li>Ask the agent to explain how the project runs its tests.</li>
        <li>
          Open the same Longhouse workspace in your phone browser and sign in.
          If you self-host, your phone needs to reach the server. A{" "}
          <Link to="/docs/configuration">private network</Link> works.
        </li>
        <li>
          Find the conversation in the timeline. Send “Which test should I run
          first, and why?” Look for the reply in that same conversation.
        </li>
      </ol>
      <div className="docs-callout">
        <p>
          <strong>Missing the send button?</strong> Sessions started with bare{" "}
          <code>claude</code> or <code>codex</code> appear in{" "}
          <Link to="/docs/search">session history</Link> after import. Longhouse
          can read them but cannot send instructions to them. Launch a new
          session with one of the commands above for remote control.
        </p>
      </div>
      <div className="docs-callout">
        <p>
          <strong>Which agents accept instructions mid-turn?</strong> {names(STEERABLE)} can be
          steered mid-turn.{" "}
          {INTERRUPTIBLE.length > 0 &&
            `${names(INTERRUPTIBLE)} take send and interrupt but not mid-turn steer. `}
          {SEND_ONLY.length > 0 && `${names(SEND_ONLY)} takes send alone. `}
          The timeline offers each session only the controls its provider can
          actually perform.
        </p>
      </div>

      <h2>Control a session from the API</h2>
      <p>
        These examples use a local demo server. For a connected workspace,
        use its address and a <Link to="/docs/api">device token</Link>.
      </p>

      <h3>See what is running</h3>
      <p>
        The timeline is the primary view. The same data is one query on the
        Machine API, which is what scripts should use. There is no{" "}
        <code>wall</code> subcommand on either binary.
      </p>
      <CodeBlock title="terminal">
        {`curl "http://localhost:8080/api/agents/sessions/wall?days=7"`}
      </CodeBlock>

      <h3>Watch recent events</h3>
      <CodeBlock title="terminal">
        {`curl -H "X-Agents-Token: $LONGHOUSE_DEVICE_TOKEN" \
  "http://localhost:8080/api/agents/sessions/SESSION_ID/events?limit=50"`}
      </CodeBlock>

      <h3>Send a message</h3>
      <p>
        Use the session page in the browser or{" "}
        <code>POST /api/agents/sessions/SESSION_ID/send-live</code> with a
        device token.
      </p>
      <p>
        The message lands in the session&apos;s directed inbox and is persisted
        before any delivery attempt. A running session picks it up and acts on
        it; a stopped one still has it waiting.
      </p>

      <h3>Continue later</h3>
      <p>
        When you come back to a session that has stopped, open the session
        detail page and use the continue action. The Machine API exposes the
        same action under <code>/api/sessions/SESSION_ID/input</code>.
      </p>

      <p>
        For the full list of CLI commands, see the{" "}
        <Link to="/docs/cli">CLI Reference</Link>. For the HTTP endpoints
        behind these commands, see the{" "}
        <Link to="/docs/api">Machine API</Link>.
      </p>
    </>
  );
}

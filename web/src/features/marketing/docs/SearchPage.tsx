import { Link } from "react-router";
import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { CodeBlock } from "./CodeBlock";
import { TerminalDemo } from "./TerminalDemo";

export default function SearchPage() {
  usePageMeta({
    title: "Search Claude Code and Codex session history | Longhouse",
    description: "Find past conversations across machines by error message or filename. Try a local search with sample data, then search your own projects.",
  });

  return (
    <>
      <h1>Search Claude Code and Codex session history across machines</h1>
      <p className="docs-subtitle">
        Remember the bug but forgot which agent fixed it? Search for a phrase
        from the error and open the original conversation.
      </p>

      <TerminalDemo />

      <h2>Find a fix from another computer</h2>
      <ol>
        <li>
          <Link to="/docs/quickstart">Connect both computers</Link> to the same
          Longhouse workspace. You can <Link to="/docs/quickstart#self-host">self-host for free</Link>.
        </li>
        <li>
          Include the project on the machine where you worked. On Mac, use{" "}
          <strong>Choose projects</strong>. On Linux, new sessions sync by default.
          Run <code>longhouse machine scope</code> to check whether older sessions are included.
        </li>
        <li>
          Open the timeline and search for a distinctive term such as{" "}
          <code>sliding-window</code>. Leave the provider filter open if you
          can’t remember whether you used Claude Code or Codex.
        </li>
        <li>
          Open a match to read the messages around the fix. If you launched
          the session through Longhouse, you can also{" "}
          <Link to="/docs/remote-control">send a follow-up from your phone</Link>.
          Imported sessions are read-only.
        </li>
      </ol>

      <h2>What gets indexed</h2>
      <p>
        Longhouse builds a full-text search index over every session it
        imports. The index covers:
      </p>
      <ul>
        <li>
          <strong>Conversation messages:</strong> both user prompts and
          assistant responses
        </li>
        <li>
          <strong>Tool calls and outputs:</strong> file edits, bash commands,
          search results, and every other tool the model used
        </li>
        <li>
          <strong>Session metadata:</strong> project name, git branch,
          working directory, timestamps
        </li>
      </ul>

      <h2>Search from a script</h2>
      <p>
        With a local demo server running on port 8080, this request finds the
        sample session. The terminal trial above runs its own server and closes
        it on exit.
      </p>
      <CodeBlock title="terminal">
        {`curl "http://127.0.0.1:8080/api/agents/sessions?query=sliding-window&limit=1"`}
      </CodeBlock>
      <p>
        For a connected workspace, use its address and authenticate with a{" "}
        <Link to="/docs/api">device token</Link>.
      </p>

      <h2>Recall</h2>
      <p>
        Recall finds matching passages across your sessions. Start with a
        keyword or phrase you remember, such as <code>rate limit</code>.
        Open a result to read the surrounding conversation.
      </p>
      <CodeBlock title="terminal">
        {`curl "http://localhost:8080/api/agents/recall?query=how+did+I+handle+auth+token+refresh"
curl "http://localhost:8080/api/agents/recall?query=fixed+the+CI+pipeline"`}
      </CodeBlock>
      <div className="docs-callout">
        <p>
          If you see <strong>By meaning</strong>, you can also search for a
          concept. For example, a search for <code>rate limit</code> can find
          a discussion of HTTP 429 errors.
        </p>
        <p>
          <strong>See also:</strong> the wall query,{" "}
          <code>GET /api/agents/sessions/wall</code>, returns active and
          recently active sessions across projects, a quick way to find what
          you or others are working on right now.
        </p>
      </div>

      <h2>Tips</h2>
      <ul>
        <li>
          Search for <strong>file names</strong> to find sessions that touched
          specific code
        </li>
        <li>
          Search for <strong>error messages</strong> to find how you solved
          similar issues before
        </li>
        <li>
          Search for <strong>tool names</strong> like "Edit" or "Bash" to find
          sessions with specific types of work
        </li>
        <li>
          Use <strong>project filters</strong> to scope results to a single
          codebase
        </li>
      </ul>
    </>
  );
}

import { CodeBlock } from "./CodeBlock";

export function TerminalDemo() {
  return (
    <>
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
    </>
  );
}

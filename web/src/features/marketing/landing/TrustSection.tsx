export function TrustSection() {
  return (
    <section className="landing-section-inner field-section landing-trust">
      <h2>Common questions</h2>
      <div>
        <details>
          <summary>Can I use Longhouse with just a phone?</summary>
          <p>You can try the sandbox and read synced sessions in your phone’s browser.
            To work on your own files, connect a computer or server with your coding agent installed and signed in.
            Longhouse hosts your workspace. Your agent runs on that machine and uses your provider account.</p>
        </details>
        <details>
          <summary>What does Longhouse import?</summary>
          <p>Transcripts can include source code, commands and secrets. On a Mac, you choose which projects sync
            and nothing is selected for you. A project you leave out never uploads, unless you start a session in it through
            Longhouse, which syncs that session only. Past sessions upload only if you include them. Hosted imports have a
            storage limit. Changing your choice later won’t delete earlier uploads.</p>
        </details>
        <details>
          <summary>Can I control an existing terminal?</summary>
          <p>Longhouse can show sessions you started on your own. To send instructions remotely, start with a
            command like <code>longhouse codex</code> or launch a new session from the app.
            If a managed terminal closes, you can continue supported conversations on that machine.</p>
        </details>
        <details>
          <summary>What permissions does the agent have?</summary>
          <p>Terminal launches use your usual settings. A turn that Longhouse runs without a terminal,
            including a follow-up after a terminal closes, uses the agent’s most permissive settings.
            It can change files and run commands without asking. Use an isolated account or machine for a trial.</p>
        </details>
        <details>
          <summary>What happens when my laptop sleeps?</summary>
          <p>Work on that laptop pauses or disconnects. You can still read synced sessions if your Longhouse server is online.
            To keep work running, launch it on a machine that stays awake.</p>
        </details>
      </div>
    </section>
  );
}

import { HANDOFF, HERO_SESSIONS, type heroFrame } from "@longhouse/video/demo";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";

export function HeroPhone({ frame }: { frame: ReturnType<typeof heroFrame> }) {
  const { active, typedChars, sentAgo, reply, list, done } = frame;
  const { prompt, session } = active;
  const sent = sentAgo >= 0;
  const typed = sent ? "" : prompt.slice(0, typedChars);
  const status = done ? "Done" : sent ? "Working" : "Ready";
  const messages = reply.filter(item => item.kind === "message");

  return (
    <div className="hero-phone-frame hero-stage-item" aria-hidden="true">
      <div className="hero-phone">
        <div className="hero-phone-screen">
          <div className="hero-phone-status">
            <span>9:41</span><span className="hero-phone-island" /><span className="hero-phone-battery" />
          </div>
          <div className="hero-phone-nav">
            <span className="hero-phone-circle">‹</span>
            <span className="hero-phone-heading">
              <strong><ProviderGlyph provider={session.glyph} variant="bare" size={18} />{session.name}</strong>
              <span>{HANDOFF.project} · {session.machine}</span>
            </span>
            <span className="hero-phone-circle">···</span>
          </div>
          <div className="hero-phone-transcript">
            {active.history.length > 0 && messages.length < 2 && (
              <div className="hero-phone-msg hero-phone-history">{session.preview}</div>
            )}
            {sent && <div className="hero-phone-user"><span>{prompt}</span></div>}
            {messages.slice(-2).map(item => (
              <div key={item.shownSec} className="hero-phone-msg">{item.text}</div>
            ))}
          </div>
          <div className="hero-phone-sheet">
            <div className={`hero-phone-state is-${status.toLowerCase()}`}>
              <i /><strong>{status}</strong><span>on {session.machine}</span>
            </div>
            <div className="hero-phone-composer">
              <span className="hero-phone-plus">+</span>
              <span className={`hero-phone-input${typed ? " has-text" : ""}`}>
                {typed || "Steer this turn"}
                {typed && <i className="hero-phone-caret" />}
              </span>
              <span className={`hero-phone-send${typed ? " is-armed" : ""}${sentAgo >= -0.12 && sentAgo < 0.18 ? " is-pressed" : ""}`}>↑</span>
            </div>
          </div>
          <div className="hero-inbox" style={{ transform: `translateX(${(list - 1) * 101}%)` }}>
            <strong>Longhouse</strong>
            {HERO_SESSIONS.map((entry, index) => (
              <div key={entry.id} className={entry === session ? "is-selected" : ""}>
                <ProviderGlyph provider={entry.glyph} variant="bare" size={21} />
                <b>{entry.name}</b>
                <span>{entry.machine}</span>
                <small>{index < frame.index || (entry === session && done) ? "Done" : "Ready"}</small>
              </div>
            ))}
          </div>
        </div>
      </div>
    </div>
  );
}

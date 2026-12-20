import "./hero-demo.css";

const TERMINALS = [
  {
    title: "Claude Code",
    detail: "macbook",
    accent: "#E8875A",
    lines: ["Fix the inventory count bug", "Reading inventory.py", "Editing count_items"],
  },
  {
    title: "Codex",
    detail: "devbox",
    accent: "#7BC9A8",
    lines: ["Make busiest_shelf return None", "Checking the empty case", "Returning None instead"],
  },
  {
    title: "OpenCode",
    detail: "homelab",
    accent: "#6FB7E8",
    lines: ["Add type hints to inventory.py", "Reading inventory.py", "Checking the module imports"],
  },
] as const;

/** Keep the phone and terminal slots in place while the PTYs load. */
export function HeroDemoFallback() {
  return (
    <div className="hero-demo hero-demo-fallback" aria-hidden="true">
      <div className="hero-stage">
        <div className="hero-phone-frame">
          <div className="hero-phone">
            <div className="hero-phone-screen">
              <div className="hero-inbox">
                <strong>Longhouse</strong>
                {TERMINALS.map(({ title, detail }, i) => (
                  <div key={title} className={i === 0 ? "is-selected" : ""}>
                    <i /><b>{title}</b><span>{detail}</span><small>Ready</small>
                  </div>
                ))}
              </div>
            </div>
          </div>
        </div>
        <div className="hero-terminals">
          {TERMINALS.map(({ title, accent, detail, lines }, i) => (
            <div key={title} className="hero-take" data-slot={i}>
              <div className="hero-demo-terminal">
                <div className="hero-demo-terminal-chrome">
                  <span className="hero-demo-terminal-title" style={{ color: accent }}>{title}</span>
                  <span className="hero-demo-terminal-detail">{detail}</span>
                </div>
                <div className="hero-demo-fallback-screen">
                  {lines.map(line => <span key={line}>{line}</span>)}
                </div>
              </div>
            </div>
          ))}
        </div>
      </div>
      <div className="hero-demo-footer" />
    </div>
  );
}

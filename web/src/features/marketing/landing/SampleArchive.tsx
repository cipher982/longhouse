import { useCallback, useEffect, useRef, useState } from "react";
import { renderHighlightedText } from "@/features/timeline/searchHighlight";
import { SearchIcon } from "@/shared/ui/icons";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";
import { trackAcquisitionEvent } from "../analytics";

// Fixed examples only. No visitor input leaves the page.
const samples = [
  {
    provider: "claude", agent: "Claude Code", machine: "macbook", project: "store",
    title: "Stop duplicate checkout requests", time: "10:42",
    prompt: "Why did one order create two charges?",
    reply: "A retry created a fresh payment key. I moved the key outside the retry loop so every attempt uses the same one.",
    file: "checkout.ts", before: "retry(() => charge(order, uuid()))",
    after: "const key = uuid()\nretry(() => charge(order, key))",
    result: "12 tests passed", launch: "longhouse claude",
  },
  {
    provider: "codex", agent: "Codex", machine: "devbox", project: "gateway",
    title: "Investigate the login timeout", time: "09:18",
    prompt: "Why does login hang when the identity server goes offline?",
    reply: "The client waited indefinitely for a response. I added a five-second timeout and a test for a stalled connection.",
    file: "client.py", before: "requests.get(url)", after: "requests.get(url, timeout=5)",
    result: "8 tests passed", launch: "longhouse codex",
  },
  {
    provider: "opencode", agent: "OpenCode", machine: "macbook", project: "store",
    title: "Fix the cart cache key", time: "Yesterday",
    prompt: "Changing stores leaves the previous cart on screen.",
    reply: "Two stores shared a cache entry. The key now includes the store ID so switching stores loads the right cart.",
    file: "cart.ts", before: "cache.get(userId)", after: "cache.get([storeId, userId])",
    result: "6 tests passed", launch: "opencode",
  },
  {
    provider: "cursor", agent: "Cursor", machine: "studio", project: "worker",
    title: "Retry failed uploads", time: "Monday",
    prompt: "Retry an upload when the connection drops.",
    reply: "Uploads now retry twice on network errors. The worker still stops immediately if the server rejects a file.",
    file: "worker.ts", before: "await upload(file)", after: "await upload(file, { retries: 2 })",
    result: "9 tests passed", launch: "cursor-agent",
  },
];

export function SampleArchive() {
  const [query, setQuery] = useState("");
  const [typed, setTyped] = useState(false);
  const recordedSearch = useRef(false);
  const [selection, setSelection] = useState(samples[0]);
  const term = query.trim();
  const words = term.toLowerCase().split(/\s+/);
  const matches = samples.filter((row) => {
    const index = Object.values(row).join(" ").toLowerCase();
    return words.every((word) => index.includes(word));
  });
  const current = matches.includes(selection) ? selection : matches[0];
  // A matching prefix during typing can still end in a miss. Count once when
  // the visitor pauses, confirms the search or leaves the field. Send no text.
  const matched = typed && term !== "" && !!current;
  const recordMatch = useCallback(() => {
    if (!matched || recordedSearch.current) return;
    recordedSearch.current = true;
    trackAcquisitionEvent("sample_typed_match");
  }, [matched]);

  useEffect(() => {
    if (!matched || recordedSearch.current) return;
    const timer = window.setTimeout(recordMatch, 500);
    return () => window.clearTimeout(timer);
  }, [query, matched, recordMatch]);

  const managed = current?.launch.startsWith("longhouse ");
  const highlight = (value: string) => renderHighlightedText(value, term);

  return (
    <section className="landing-section-inner sample" id="sessions" aria-label="Sample session archive">
      <div className="sample-heading">
        <h2>Find an old session</h2>
        <span>4 examples · 3 machines</span>
      </div>
      <div className="sample-book">
        <div className="sample-bar">
          <label>
            <SearchIcon width={19} height={19} />
            <input
              type="search" aria-label="Search sample sessions" maxLength={100}
              placeholder="Search by phrase, file or machine" autoComplete="off"
              value={query}
              onChange={(event) => { setTyped(true); setQuery(event.target.value); }}
              onBlur={recordMatch}
              onKeyDown={(event) => { if (event.key === "Enter") recordMatch(); }}
            />
          </label>
          <div className="sample-examples">
            Try
            {["retry", "timeout", "macbook"].map((word) => (
              <button key={word} type="button" aria-pressed={word === term}
                onClick={() => {
                  setTyped(false);
                  setQuery(word === term ? "" : word);
                  if (word !== term) trackAcquisitionEvent("sample_search", { example: word });
                }}>{word}</button>
            ))}
          </div>
        </div>
        <span className="field-reader" role="status">{matches.length} matching session{matches.length === 1 ? "" : "s"}</span>
        {current ? (
          <div className="sample-columns">
            <div className="sample-list">
              {matches.map((row) => (
                <button type="button" key={row.title} aria-pressed={current === row}
                  onClick={() => {
                    setSelection(row);
                    trackAcquisitionEvent("sample_open", { provider: row.provider });
                  }}>
                  <ProviderGlyph provider={row.provider} size={21} variant="bare" />
                  <span>
                    <strong>{highlight(row.title)}</strong>
                    <small>{highlight(row.agent)} · {highlight(row.machine)} / {highlight(row.project)}</small>
                  </span>
                  <small>{row.time}</small>
                </button>
              ))}
            </div>
            <article className="sample-detail" aria-live="polite">
              <div className="sample-source">
                <code>$ {highlight(current.launch)}</code>
                <span>{managed ? "Managed" : "Read only"}</span>
              </div>
              <p><b>You</b> {highlight(current.prompt)}</p>
              <p><b>{current.agent}</b> {highlight(current.reply)}</p>
              <pre><span>{highlight(current.file)}</span>{"\n"}<del>− {highlight(current.before)}</del>{"\n"}<ins>+ {highlight(current.after.replaceAll("\n", "\n+ "))}</ins></pre>
              <small>✓ {current.result}</small>
            </article>
          </div>
        ) : (
          <p className="sample-empty">No sample sessions match. <button type="button" onClick={() => setQuery("")}>Clear search</button></p>
        )}
      </div>
      <p className="sample-caption">
        {current && (managed
          ? `You started ${current.agent} with Longhouse. You can send a follow-up from your phone while it runs on ${current.machine}. `
          : `Longhouse imported this ${current.agent} session. You can search its history. Longhouse can’t send messages to this terminal. `)}
        <a href="#steer-playground">See how remote control works</a>
      </p>
    </section>
  );
}

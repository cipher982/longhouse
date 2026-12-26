import { useLayoutEffect, useRef } from "react";
import { Link } from "react-router";
import type { ToolInteraction } from "@/shared/session/model";
import {
  flattenSubagentTree,
  formatCompactTokens,
  formatToolInput,
  formatTurnDuration,
  getEditStat,
  getToolInputRecord,
  isChecklistWriteInteraction,
  isToolInteractionDropped,
  parseLonghouseOutput,
  subagentLabel,
  subagentLiveTone,
  summarizeSubagents,
} from "@/shared/session/model";
import { planFromToolInput } from "@/shared/session/model/planSteps";
import { CodeFence, detectLanguage } from "../CodeFence";
import { EditDiffView } from "../EditDiffView";
import { hasLiteBodies, useFullToolInteraction } from "../liteBodies";
import { useRunningCallState } from "../RunningCallRow";
import { PlanStepList } from "../SessionPlan";
import { MediaStrip, mediaRefsForEvents } from "./TimelineMedia";

function CodeBlock({
  text,
  language,
  variant = "input",
}: {
  text: string;
  language: string | null;
  variant?: "input" | "output";
}) {
  return (
    <CodeFence
      text={text}
      language={language}
      variant={variant}
      maxHeight={variant === "output" ? 420 : 320}
      wrapLongLines
      colorizeAnsi={variant === "output"}
    />
  );
}

/** Bounded, click-free output preview of a collapsed tool call. */
export function ToolOutputPreview({
  text,
  failed = false,
  pending = false,
}: {
  text: string;
  failed?: boolean;
  pending?: boolean;
}) {
  const wellRef = useRef<HTMLDivElement | null>(null);

  useLayoutEffect(() => {
    if (!pending || !wellRef.current) return;
    wellRef.current.scrollTop = wellRef.current.scrollHeight;
  }, [pending, text]);

  return (
    <div
      ref={wellRef}
      className={`tl-tool-preview${failed ? " tl-tool-preview--failure" : ""}${pending ? " tl-tool-preview--pending" : ""}`}
      data-testid={failed ? "tool-failure-preview" : "tool-output-preview"}
      role="note"
    >
      <span className="sr-only">{failed ? "Error output: " : "Tool output: "}</span>
      <pre className="tl-tool-preview__text">{text}</pre>
    </div>
  );
}

/** Inline metadata row rendered underneath an expanded tool row. */
export function ToolDetail({ interaction, renderMedia }: { interaction: ToolInteraction; renderMedia: boolean }) {
  // Rows from a lite page carry previews; only those mount the body loader.
  return hasLiteBodies(interaction) ? (
    <LiteToolDetail interaction={interaction} renderMedia={renderMedia} />
  ) : (
    <ToolDetailView interaction={interaction} renderMedia={renderMedia} />
  );
}

function LiteToolDetail({ interaction, renderMedia }: { interaction: ToolInteraction; renderMedia: boolean }) {
  const full = useFullToolInteraction(interaction);
  return (
    <>
      {full.loading ? (
        <div className="tl-detail__empty" data-testid="tool-body-loading">Loading the full output…</div>
      ) : full.failed ? (
        <div className="tl-detail__empty" data-testid="tool-body-failed">
          The full output didn't load; this is the preview.
        </div>
      ) : null}
      <ToolDetailView interaction={full.interaction} renderMedia={renderMedia} />
    </>
  );
}

/** Why an unanswered call shows no output yet, from the session's evidence. */
function AwaitingResultNote({ interaction }: { interaction: ToolInteraction }) {
  const run = useRunningCallState(interaction);
  return <>{run.enabled ? run.detailNote : "No output recorded yet."}</>;
}

function ToolDetailView({
  interaction,
  renderMedia,
}: {
  interaction: ToolInteraction;
  renderMedia: boolean;
}) {
  const rawInput = interaction.callEvent?.tool_input_json;
  const presentation = interaction.presentation;
  const presentedInput = presentation?.wrapper_recedes ? presentation.tool_input_json : rawInput;
  const inputRecord = getToolInputRecord(presentedInput);
  const inputText = formatToolInput(presentedInput);
  const editStat = getEditStat(interaction);
  // A plan-writing call reads as the plan it wrote, like the dock's open view.
  const plan = isChecklistWriteInteraction(interaction) ? planFromToolInput(presentedInput) : null;
  const hasInput = inputRecord
    ? Object.keys(inputRecord).length > 0
    : Boolean(inputText?.trim());
  const parsedOutput = interaction.resultEvent?.tool_output_text
    ? parseLonghouseOutput(interaction.resultEvent.tool_output_text)
    : null;
  const outputText = parsedOutput
    ? parsedOutput.output
    : interaction.resultEvent?.tool_output_text || null;
  const awaitingResult = !interaction.resultEvent && interaction.pairing !== "orphan";
  const dropped = isToolInteractionDropped(interaction);
  const mediaRefs = renderMedia ? mediaRefsForEvents(interaction.callEvent, interaction.resultEvent) : [];
  // A plan call that landed says everything in its steps; one that failed,
  // dropped or is still waiting keeps the note that says so.
  const planSaysItAll =
    plan != null &&
    !outputText &&
    !dropped &&
    !awaitingResult &&
    interaction.callEvent?.tool_call_state !== "failed" &&
    mediaRefs.length === 0;

  return (
    <div className="tl-detail">
      {presentation?.disposition === "parsed" ? (
        <section className="tl-detail__block" data-testid="tool-presentation-provenance">
          <div className="tl-detail__label">
            Parsed structure · via {presentation.execution_method || presentation.source_tool_name}
          </div>
          {(presentation.children ?? []).map((child, index) => (
            <div className="tl-detail__empty" key={`${child.rule_id}:${index}`}>
              <strong>{child.label}</strong>
              {child.tool_name !== child.label ? ` · ${child.tool_name}` : ""}
              {child.tool_input_json != null ? ` · ${(formatToolInput(child.tool_input_json) || "").replace(/\n/g, " ").slice(0, 180)}` : ""}
              {presentation.wrapper_recedes ? "" : " · result remains attributed to the enclosing wrapper"}
            </div>
          ))}
        </section>
      ) : null}
      {plan ? (
        <section className="tl-detail__block" data-testid="tool-plan-steps">
          <div className="tl-detail__label">plan</div>
          <PlanStepList items={plan.items} explanation={plan.explanation} inline />
        </section>
      ) : editStat.patch ? (
        <EditDiffView stat={editStat} />
      ) : hasInput ? (
        <section className="tl-detail__block">
          <div className="tl-detail__label">input</div>
          <CodeBlock
            text={inputText!}
            language={inputRecord ? "json" : detectLanguage(inputText!, { toolName: interaction.toolName })}
            variant="input"
          />
        </section>
      ) : null}
      {planSaysItAll ? null : (
        <section className="tl-detail__block">
          <div className="tl-detail__label">output</div>
          {outputText ? (
            <CodeBlock
              text={outputText}
              language={detectLanguage(outputText, {
                filePath: typeof inputRecord?.file_path === "string" ? inputRecord.file_path : null,
                toolName: interaction.toolName,
              })}
              variant="output"
            />
          ) : (
            <div className="tl-detail__empty">
              {dropped
                ? "Tool call dropped. No result was ever recorded."
                : interaction.callEvent?.tool_call_state === "failed"
                  ? "The tool failed without recording any output."
                  : awaitingResult
                    ? <AwaitingResultNote interaction={interaction} />
                    : "No output recorded."}
            </div>
          )}
          <MediaStrip mediaRefs={mediaRefs} variant="tool" />
        </section>
      )}
      {presentation?.wrapper_recedes && rawInput != null ? (
        <section className="tl-detail__block">
          <div className="tl-detail__label">raw enclosing {presentation.source_tool_name}</div>
          <CodeBlock text={formatToolInput(rawInput) || ""} language="javascript" variant="input" />
        </section>
      ) : null}
    </div>
  );
}

/**
 * Workers this tool call spawned, as a node the reader opens — not as separate
 * sessions in the timeline, and not spliced into this transcript. A 22-agent
 * fan-out inlined would bury the session it belongs to.
 */
export function SubagentNode({ interaction }: { interaction: ToolInteraction }) {
  const children = interaction.children ?? [];
  if (children.length === 0) return null;
  const treeRows = flattenSubagentTree(children);
  const list = (
    <ul className="tl-subagents__list">
      {treeRows.map(({ child, depth }) => {
        const tone = subagentLiveTone(child);
        const metaParts: string[] = [tone];
        if (child.duration_ms != null && child.duration_ms > 0) {
          metaParts.push(formatTurnDuration(child.duration_ms));
        }
        if (child.total_tokens != null && child.total_tokens > 0) {
          metaParts.push(`${formatCompactTokens(child.total_tokens)} tok`);
        }
        metaParts.push(`${child.tool_calls} ${child.tool_calls === 1 ? "call" : "calls"}`);
        return (
          <li
            key={child.session_id}
            className="tl-subagents__item"
            style={depth > 0 ? { paddingLeft: `${depth * 14}px` } : undefined}
            data-spawn-depth={depth}
          >
            <Link className="tl-subagents__link" to={`/timeline/${child.session_id}`}>
              <span className={`tl-subagents__status tl-subagents__status--${tone}`} aria-hidden="true" />
              {child.agent_type ? <span className="tl-subagents__badge">{child.agent_type}</span> : null}
              {child.is_fork ? <span className="tl-subagents__badge tl-subagents__badge--fork">fork</span> : null}
              <span className="tl-subagents__label">{subagentLabel(child)}</span>
              <span className="tl-subagents__meta">{metaParts.join(" · ")}</span>
            </Link>
          </li>
        );
      })}
    </ul>
  );
  // The call's own row already says there is one.
  if (children.length === 1) return <div className="tl-subagents" data-testid="tool-subagents">{list}</div>;
  return (
    <details className="tl-subagents" data-testid="tool-subagents">
      <summary className="tl-subagents__summary">
        <span className="tl-subagents__count">{summarizeSubagents(children)}</span>
      </summary>
      {list}
    </details>
  );
}

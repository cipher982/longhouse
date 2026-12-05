import { Fragment, memo } from "react";
import { splitPlainTextUrls } from "../../shared/session/model/linkTargets";

/**
 * Renders user/plain message text verbatim (`white-space: pre-wrap`) with bare
 * http(s) URLs turned into clickable links. Avoids Markdown parsing so pasted
 * emails, logs, dividers (`===` / `---`), and markup stay literal.
 */
export const PlainTextBody = memo(function PlainTextBody({ content }: { content: string }) {
  const segments = splitPlainTextUrls(content);
  return (
    <div className="tl-msg__plain">
      {segments.map((segment, index) =>
        segment.kind === "link" ? (
          <a key={index} href={segment.href} target="_blank" rel="noreferrer noopener">
            {segment.text}
          </a>
        ) : (
          <Fragment key={index}>{segment.text}</Fragment>
        ),
      )}
    </div>
  );
});

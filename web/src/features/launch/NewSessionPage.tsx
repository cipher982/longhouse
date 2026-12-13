/**
 * `/timeline/new`: the new-session composer as the main pane beside the
 * session rail (SessionRailLayout). `?machine=<device id>` preselects a machine (the Machines
 * page's "New session").
 */
import { useContext } from "react";
import { createPortal } from "react-dom";
import { useHeaderSlot } from "@/app/headerSlot";
import { DraftTarget } from "./LaunchDraft";

export default function NewSessionPage() {
  const headerSlot = useHeaderSlot();
  const attach = useContext(DraftTarget);
  return (
    <>
      {headerSlot ? createPortal(<span className="new-session__bar-title">New session</span>, headerSlot) : null}
      <div style={{ display: "contents" }} ref={attach} />
    </>
  );
}

import { IOS_TESTFLIGHT_URL, MAC_DOWNLOAD_URL } from "./links";
import { trackAcquisitionEvent } from "../analytics";

export function MachineSurfaceSection() {
  return (
    <section className="landing-section-inner field-section" id="execution">
      <h2>How it works</h2>
      <ol className="field-steps">
        <li>
          <strong>Create your free Longhouse.</strong> Sign up, verify your email and launch it from your dashboard.
          You’ll get a private address such as <code>yourname.longhouse.ai</code>.
        </li>
        <li>
          <strong>Connect each computer you code on.</strong> Run the command from your dashboard or install the{" "}
          <a href={MAC_DOWNLOAD_URL} onClick={() => trackAcquisitionEvent("mac_download_click", {
            surface: "landing", placement: "hero_steps", method: "direct_download",
          })}>Mac app (Apple silicon, macOS 14+)</a>. Choose how much history to import.
        </li>
        <li>
          <strong>Open a session.</strong> Search from a browser or the{" "}
          <a href={IOS_TESTFLIGHT_URL} onClick={() => trackAcquisitionEvent("ios_download_click", {
            surface: "landing", placement: "hero_steps", method: "testflight",
          })}>iPhone beta</a>. You can also start a new task on a connected computer or
          use the <a href="/docs/cli">CLI</a> and <a href="/docs/api">API</a>.
        </li>
      </ol>
    </section>
  );
}

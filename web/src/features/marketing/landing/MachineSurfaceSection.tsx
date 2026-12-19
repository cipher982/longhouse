import { IOS_TESTFLIGHT_URL, MAC_DOWNLOAD_URL, SIGNUP_URL } from "./links";
import { trackAcquisitionEvent } from "../analytics";

export function MachineSurfaceSection() {
  return (
    <section className="landing-section-inner field-section" id="execution">
      <h2>How it works</h2>
      <ol className="field-steps">
        <li>
          <strong>Start on your phone or computer.</strong>{" "}
          <a href={SIGNUP_URL} onClick={() => trackAcquisitionEvent("hosted_signup_click", {
            surface: "landing", placement: "setup", plan: "hosted_starter",
          })}>Create your free account</a>, verify your email and launch your workspace from the dashboard.
          We’ll email you a setup link to open on your computer.
        </li>
        <li>
          <strong>Connect your computer.</strong> Run the setup command or install the{" "}
          <a href={MAC_DOWNLOAD_URL} onClick={() => trackAcquisitionEvent("mac_download_click", {
            surface: "landing", placement: "hero_steps", method: "direct_download",
          })}>Mac app (Apple silicon, macOS 14+)</a>. Choose how much history to import.
        </li>
        <li>
          <strong>Go back to your phone.</strong> Open your workspace in a browser or the{" "}
          <a href={IOS_TESTFLIGHT_URL} onClick={() => trackAcquisitionEvent("ios_download_click", {
            surface: "landing", placement: "hero_steps", method: "testflight",
          })}>iPhone beta</a>. Tap <strong>New session</strong> or <strong>Start a session</strong>. Keep the computer awake while your agent works.
        </li>
      </ol>
    </section>
  );
}

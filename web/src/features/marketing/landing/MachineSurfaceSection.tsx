import { IOS_TESTFLIGHT_URL, MAC_DOWNLOAD_URL, SIGNUP_URL } from "./links";
import { trackAcquisitionEvent } from "../analytics";

export function MachineSurfaceSection() {
  return (
    <section className="landing-section-inner field-section" id="execution">
      <h2>How it works</h2>
      <div className="field-steps">
        <h3>On your computer</h3>
        <p>After setup, put <code>longhouse</code> before your usual command.</p>
        <div className="field-commands">
          <code>longhouse claude</code>
          <code>longhouse codex</code>
        </div>
        <h3>On your phone</h3>
        <p>
          Open the session in your browser or the{" "}
          <a href={IOS_TESTFLIGHT_URL} onClick={() => trackAcquisitionEvent("ios_download_click", {
            surface: "landing", placement: "hero_steps", method: "testflight",
          })}>iPhone beta</a>. Read the output and send a follow-up. Your agent keeps working in the same folder
          as long as your computer stays awake.
        </p>
        <details>
          <summary>How do I connect my first computer?</summary>
          <p>
            <a href={SIGNUP_URL} onClick={() => trackAcquisitionEvent("hosted_signup_click", {
              surface: "landing", placement: "setup", plan: "hosted_starter",
            })}>Create your free account</a>, verify your email and launch your workspace from the dashboard.
            We’ll email you a setup link to open on your computer.
          </p>
          <p>
            Run the setup command or install the{" "}
            <a href={MAC_DOWNLOAD_URL} onClick={() => trackAcquisitionEvent("mac_download_click", {
              surface: "landing", placement: "hero_steps", method: "direct_download",
            })}>Mac app (Apple silicon, macOS 14+)</a>. Choose how much history to import and approve the connection.
            You can also start a new session from your phone once your computer is connected.
          </p>
        </details>
      </div>
    </section>
  );
}

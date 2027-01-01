import { BETA_CODE, IOS_TESTFLIGHT_URL, MAC_DOWNLOAD_URL, SELF_HOST_GUIDE_PATH, SIGNUP_URL } from "./links";
import { trackAcquisitionEvent } from "../analytics";

export function MachineSurfaceSection() {
  return (
    <section className="landing-section-inner field-section" id="execution">
      <div>
        <h2>How it works</h2>
        <img
          className="field-windows"
          src="/images/landing/cabin-windows.webp?v=20261219-1"
          srcSet="/images/landing/cabin-windows.webp?v=20261219-1 540w, /images/landing/cabin-windows-large.webp?v=20261219-1 1170w"
          sizes="(max-width: 760px) 95vw, (max-width: 1244px) 36vw, 448px"
          width="540"
          height="225"
          loading="lazy"
          alt="One very long dog stretches across three cabin windows, tail on the left and nose on the right."
        />
      </div>
      <div className="field-steps">
        <h3>On your computer</h3>
        <p>After setup, start your agent in the project folder.</p>
        <div className="field-commands">
          <code>longhouse claude</code>
          <code>longhouse codex</code>
        </div>
        <h3>On your phone</h3>
        <p>
          Open the same session in your browser. Read what changed and send the next instruction.
          Your computer needs to stay awake.
        </p>
        <h3>Later</h3>
        <p>Search by a phrase, filename or machine to find the conversation again.</p>
        <div className="field-step-links">
          <a href="/docs/remote-control">Phone setup</a>
          <a href="/docs/search">Search session history</a>
          <a href={SELF_HOST_GUIDE_PATH} onClick={() => trackAcquisitionEvent("self_host_cta_click", {
            surface: "landing", placement: "setup",
          })}>Host it yourself</a>
          <a href="#live-demo" aria-label="Try live demo with Claude Code" onClick={() => {
            const demo = document.querySelector<HTMLDetailsElement>("#live-demo");
            if (demo) demo.open = true;
          }}>Try live demo</a>
        </div>
        <details>
          <summary>How do I connect my first computer?</summary>
          <p>
            <a href={SIGNUP_URL} onClick={() => trackAcquisitionEvent("hosted_signup_click", {
              surface: "landing", placement: "setup", plan: "hosted_starter",
            })}>Sign up for Hosted</a>, verify your email and choose your address. Hosted is $20/month.
            Beta testers pay nothing while seats last: enter code <strong>{BETA_CODE}</strong> at checkout and
            you won’t be charged or asked for a card. We’ll email setup instructions for your computer.
          </p>
          <p>
            Install the{" "}
            <a href={MAC_DOWNLOAD_URL} onClick={() => trackAcquisitionEvent("mac_download_click", {
              surface: "landing", placement: "hero_steps", method: "direct_download",
            })}>Mac app (Apple silicon, macOS 14+)</a>. Search your past sessions right away, then connect and choose which projects sync.
            Once connected, start a new session in your browser or the{" "}
            <a href={IOS_TESTFLIGHT_URL} onClick={() => trackAcquisitionEvent("ios_download_click", {
              surface: "landing", placement: "hero_steps", method: "testflight",
            })}>iPhone beta</a>.
          </p>
        </details>
      </div>
    </section>
  );
}

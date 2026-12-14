import { RemoteScenePlayer } from "../remote-scene/RemoteScenePlayer";
import "./remote-work-scene.css";

export function RemoteWorkSceneSection() {
  return (
    <section id="continuous-work" className="landing-remote-scene">
      <div className="landing-section-inner">
        <div className="landing-remote-scene-player">
          <RemoteScenePlayer />
        </div>
        <p className="landing-remote-scene-note">
          The first task is a recording of Claude Code. Your browser simulates the rest.
        </p>
      </div>
    </section>
  );
}

// Entry for the iOS transcript document (ios/Resources/Transcript/transcript.html).
// The app's WKWebView calls these globals; their names and arguments are
// the bridge protocol, so they must not change without the Swift side.
import { installDocumentDelegates } from "./delegates";
import { updateAgo } from "./liveLine";
import { applyReturnContext, disarmReturn, readingMemory, readingPlace, renderTranscript, waitForTranscriptFrame } from "./render";
import { installScrollOwner, scrollStats, setStickToBottom } from "./scroll";

declare global {
  interface Window {
    renderTranscript: typeof renderTranscript;
    setStickToBottom: typeof setStickToBottom;
    waitForTranscriptFrame: typeof waitForTranscriptFrame;
    readingPlace: typeof readingPlace;
    readingMemory: typeof readingMemory;
    applyReturnContext: typeof applyReturnContext;
    disarmReturn: typeof disarmReturn;
    __lhScrollStats: typeof scrollStats;
  }
}

window.waitForTranscriptFrame = waitForTranscriptFrame;
window.setStickToBottom = setStickToBottom;
window.renderTranscript = renderTranscript;
window.readingPlace = readingPlace;
window.readingMemory = readingMemory;
window.applyReturnContext = applyReturnContext;
window.disarmReturn = disarmReturn;
window.__lhScrollStats = scrollStats;
installDocumentDelegates();
installScrollOwner(document.getElementById("root")!);
setInterval(updateAgo, 30_000);

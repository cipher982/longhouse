import { existsSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { edits, isBanner, type Edit } from "../src/portfolio/edits";
import { cards } from "../src/portfolio/Signal";

const captions: Record<Edit | (typeof cards)[number], string[]> = {
  Walkthrough: [
    "Three tests passed. Then you remember the edge case you missed. Send Claude Code one more test from your phone and watch it run on your Mac.",
    "Start Claude Code with longhouse claude. Walk away. Open the same session on iOS and tell Claude what to try next. Your Mac still runs the code.",
  ],
  Desk: [
    "The best time to remember a missing test is apparently right after you leave your desk. Longhouse lets you send it from your phone.",
    "Leave your Mac running. Ask Claude Code for one more test from your phone. Read the result on the way back.",
  ],
  Pocket: [
    "Ten green runs. Still suspicious? Ask Claude Code to run the flaky checkout test 100 times in random order. You can do it from your phone.",
    "That checkout test fails about once in ten runs. Ask for a hundred from iOS. Your phone sends the message. Your machine runs the tests.",
  ],
  Recall: [
    "You remember the word “flaky.” Was it Claude Code or Codex? Which machine? Search once in Longhouse and open the matching message.",
    "Somewhere in last week’s coding sessions is the reason that checkout test failed. Find the conversation by searching for a word you remember.",
  ],
  Relay: [
    "Three tests passed when you left the desk. Four by the time you got back. The extra test came from your phone.",
    "Send the next instruction from iOS. See it land in the same Claude Code session on your Mac.",
  ],
  Signal: [
    "Halfway down the stairs, you remember one more thing. Send it to Claude Code from your phone.",
    "One more test. Zero trips back upstairs. Start Claude Code with Longhouse and keep the session within reach on iOS.",
  ],
  Strip: [
    "Your Mac is still running Claude Code. Send the next instruction from iOS.",
    "Start a session in your terminal with longhouse claude. Follow up from your phone.",
  ],
  Cabin: [
    "Which machine had that session? Search your coding history across machines with Longhouse.",
    "Find the exact message you remember from Claude Code or Codex. Try Longhouse free during the hosted alpha.",
  ],
  InFlight: [
    "One more test before dinner. Ask Claude Code from your phone while the work stays on your Mac.",
    "The fix passed the suite. Send the edge case you just thought of from iOS.",
  ],
  Takeaway: [
    "Out of the office. Still in the session. Send the next prompt from your phone with Longhouse.",
    "Leave the keyboard behind. Keep your coding session open on iOS.",
  ],
  Index: [
    "Was it Claude Code or Codex that fixed the flaky test? Search both in Longhouse.",
    "You remember the bug. Longhouse remembers the conversation.",
  ],
  Source: [
    "Your coding agents run on your computers. Longhouse gives you a timeline you can search from the web or iOS.",
    "Run Longhouse yourself or try the free hosted alpha. Either way, your agents use the tools and accounts on your machines.",
  ],
};

const names = { Takeaway: "Out of office", Index: "Who fixed it?", InFlight: "Before dinner", Source: "Your machines" };

export function gallery(out: string) {
  const copy: string[] = [];
  const panels = [...(Object.keys(edits) as Edit[]), ...cards]
    .map((id) => {
      const video = id in edits ? edits[id as Edit] : undefined;
      const loop = video && isBanner(id as Edit);
      const file = id + (video ? ".mp4" : ".png");
      if (!existsSync(join(out, file))) return "";
      const title = video?.title ?? names[id as keyof typeof names];
      const group = video ? (loop ? "Loops" : "Films") : "Posters";
      const meta = video ? video.width + " × " + video.height + " · " + video.seconds + " s" : "1080 × 1350";
      const options = captions[id].map((line) => line + " https://longhouse.ai");
      copy.push([file, ...options].join("\n\n"));
      const gif = existsSync(join(out, id + ".gif"));
      return `<article data-group="${group}" id="${id}">
      <div class="art">${video ? `<video controls playsinline preload="none" poster="${id}.png" ${loop ? "loop muted" : ""} src="${file}"></video>` : `<img src="${file}" alt="${title}">`}</div>
      <div class="info"><small>${meta}</small><h2>${title}</h2>
      <div class="actions"><a download href="${file}">↓ ${video ? "MP4" : "PNG"}</a>${video ? `<a download href="${id}.png">Cover</a>` : ""}${gif ? `<a download href="${id}.gif">GIF</a>` : ""}</div>
      <p>${options[0]}</p><p hidden>${options[1]}</p>
      <div class="actions"><button data-action="swap">Other caption</button><button data-action="copy">Copy caption</button></div></div>
    </article>`;
    })
    .join("");
  writeFileSync(join(out, "Captions.txt"), copy.join("\n\n\n") + "\n");
  writeFileSync(
    join(out, "index.html"),
    `<!doctype html><html lang="en"><meta charset="utf-8">
  <meta name="viewport" content="width=device-width,initial-scale=1">
  <title>Longhouse | Films and artwork</title>
  <style>
    *{box-sizing:border-box}body{margin:0;background:#15110e;color:#fff5e1;font:17px/1.5 system-ui,sans-serif}
    header{background:#faf6eb;color:#1e1510;padding:48px max(5vw,(100vw - 1300px)/2)}
    h1,h2{font:normal 72px/1 Georgia,serif;letter-spacing:-.055em;margin:0 0 20px}
    header span{color:#a13710} header p{max-width:720px;margin:0}
    nav,main{width:min(90vw,1300px);margin:auto}nav,.actions{display:flex;gap:10px;align-items:center;flex-wrap:wrap}
    nav{padding:22px 0}nav a{margin-left:auto}
    a,button{border:1px solid #685039;background:transparent;color:#ffcd7c;text-decoration:none;cursor:pointer;
      font:600 14px system-ui;padding:10px 16px;border-radius:24px}
    a:focus-visible,button:focus-visible{outline:2px solid white}
    button:hover,a:hover,button[aria-pressed=true],.actions a:first-child{background:#ffc46c;color:#19120b}
    article{display:grid;grid-template-columns:1.75fr 1fr;gap:42px;padding:32px 0;border-top:1px solid #483526;align-items:center}
    .art{background:#0d0a09;display:grid;place-items:center;border-radius:14px;overflow:hidden}
    video,img{display:block;width:100%;max-height:67vh;object-fit:contain}
    small{color:#eaba73;letter-spacing:.12em;font:15px monospace}
    h2{font-size:42px;margin:14px 0 24px}p{overflow-wrap:anywhere}article[hidden]{display:none}
    @media(max-width:800px){article{grid-template-columns:1fr;gap:18px}nav a{margin-left:0}h1{font-size:48px}h2{font-size:32px}header{padding-block:32px}}
  </style>
  <header><h1>Longhouse<span>.</span></h1>
    <p>Start with <b>One more test</b> for the full demo or <b>Away from your desk</b> for X. Each piece has two captions. The examples use scripted conversations and recorded interface states.</p></header>
  <nav>${["All", "Films", "Loops", "Posters"].map((item, i) => `<button aria-pressed="${!i}">${item}</button>`).join("")}
    <a download href="Captions.txt">↓ All captions</a></nav>
  <main>${panels}</main>
  <script>
  const each=(s,fn)=>document.querySelectorAll(s).forEach(fn);
  each('nav button',tab=>tab.onclick=()=>{
    each('nav button',b=>b.setAttribute('aria-pressed',String(tab===b)));
    each('article',a=>{a.hidden=tab.textContent!=='All'&&tab.textContent!==a.dataset.group;if(a.hidden)a.querySelector('video')?.pause()});
  });
  each('video',v=>v.onplay=()=>each('video',u=>{if(u!==v)u.pause()}));
  each('[data-action=swap]',b=>b.onclick=()=>b.closest('article').querySelectorAll('p').forEach(p=>p.hidden=!p.hidden));
  each('[data-action=copy]',b=>b.onclick=async()=>{
    const p=b.closest('article').querySelector('p:not([hidden])');
    try{await navigator.clipboard.writeText(p.textContent);b.textContent="Copied"}
    catch{const range=document.createRange();range.selectNodeContents(p);getSelection().removeAllRanges();getSelection().addRange(range);b.textContent="Text selected"}
    setTimeout(()=>b.textContent='Copy caption',1800);
  });
  </script></html>`,
  );
}

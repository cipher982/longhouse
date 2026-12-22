import { existsSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { edits, isBanner, type Edit } from "../src/portfolio/edits";
import { cards } from "../src/portfolio/Signal";

const captions: Record<Edit | (typeof cards)[number], string[]> = {
  Walkthrough: [
    "Here’s how to continue a Claude Code session from an iPhone while the code runs on your Mac.",
    "Longhouse keeps the session on your Mac open to follow-up messages from your phone.",
  ],
  Desk: [
    "The inventory tests passed without ever checking an empty shelf. The next message asks Claude to add that case.",
    "Longhouse lets you send a follow-up to the Claude Code session you left running at your desk.",
  ],
  Pocket: [
    "The checkout test used to fail about once in ten runs. Claude tried it 100 times with a fresh cart for each test.",
    "A message from an iPhone asks Claude Code to rerun the flaky checkout test 100 times in random order.",
  ],
  Recall: [
    "You can search for a word you remember from a conversation even if you’ve forgotten which coding agent you were using.",
    "Searching for “flaky” turns up an old conversation about a coupon test that failed in CI.",
  ],
  Relay: [
    "Watch the terminal on the left when the message goes out from the phone.",
    "Longhouse sends the message from iOS straight to the running Claude Code session.",
  ],
  WebRelay: [
    "Watch what happens in the Mac terminal when you click Send in Longhouse.",
    "You can ask Claude Code to add another test from your browser while the session runs on your Mac.",
  ],
  Signal: [
    "Run “longhouse claude” on your Mac to start a session you can message from iOS.",
    "Claude adds the test requested from the phone to the project that’s already open on the Mac.",
  ],
  Strip: [
    "Longhouse for iOS lets you ask Claude Code to rerun a test while you’re away from your computer.",
    "You can read the latest reply on your phone and send the next instruction from there.",
  ],
  Cabin: [
    "Longhouse keeps a searchable history of coding sessions across your computers.",
    "You can look up an old Claude Code or Codex conversation in Longhouse even after the terminal window is gone.",
  ],
  InFlight: [
    "You can ask Claude Code for another test while you’re away from your keyboard.",
    "“Add a test for an empty shelf” went straight from the phone to Claude Code on the Mac.",
  ],
  Takeaway: [
    "Two tests were sharing a cached cart. Claude gave each test its own cart and reran the suite in random order.",
    "The conversation on this iPhone is with Claude Code running on a Mac.",
  ],
  Index: [
    "A search for “flaky” finds the checkout test and the original question about why it failed.",
    "Longhouse shows the matching message so you can tell which session to reopen.",
  ],
  Source: [
    "Longhouse is an open source app for finding and continuing your coding sessions.",
    "You can self-host Longhouse for free or subscribe to Hosted for twenty dollars a month.",
  ],
};

const names = {
  Takeaway: "Checkout conversation",
  Index: "Search results",
  InFlight: "Claude Code on iOS",
  Source: "Cabin print",
};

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
      const options = captions[id].map((line) => line + "\nhttps://longhouse.ai");
      copy.push([file, ...options].join("\n\n"));
      const gif = existsSync(join(out, id + ".gif"));
      return `<article data-group="${group}" id="${id}">
      <div class="art">${video ? `<video aria-label="${title}" playsinline preload="none" poster="${id}.png" ${loop ? "loop muted" : ""} src="${file}"></video>` : `<img src="${file}" alt="${title}">`}</div>
      <div class="info"><small>${meta}</small><h2>${title}</h2>
      <div class="actions">${video ? `<button data-action="play">Play</button>` : ""}<a download href="${file}">↓ ${video ? "MP4" : "PNG"}</a>${video ? `<a download href="${id}.png">Cover</a>` : ""}${gif ? `<a download href="${id}.gif">GIF</a>` : ""}</div>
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
    *{box-sizing:border-box}
    body{width:min(90vw,1350px);margin:0 auto 70px;background:#f9f7ef;color:#211e18;font:17px/1.5 system-ui,sans-serif}
    header,nav,.actions{display:flex;align-items:center;gap:10px;flex-wrap:wrap}
    header{padding:44px 0 32px;justify-content:space-between;border-bottom:2px solid}
    h1,h2{font:normal 63px/1.05 Georgia,serif;letter-spacing:-.04em;margin:0}
    header p{font-size:15px;max-width:420px;margin:0}
    nav{padding:19px 0}nav a{margin-left:auto}
    a,button{border:1px solid #aea99b;color:inherit;background:transparent;text-decoration:none;cursor:pointer;
      font:550 14px system-ui;padding:10px 14px;border-radius:5px}
    a:focus-visible,button:focus-visible{outline:3px solid #885c0d;outline-offset:3px}
    button[aria-pressed=true],.actions a:first-child,[data-action=play]{background:#211e18;color:#f9f7ef;border-color:#211e18}
    button:hover,a:hover{background:#ffbd48;color:#211e18}
    article{display:grid;grid-template-columns:minmax(0,1.75fr) minmax(0,1fr);gap:52px;padding:44px 0;border-top:1px solid #bbb5a3;align-items:center}
    .art{display:grid;place-items:center}
    video:not([controls]){cursor:pointer}video,img{display:block;max-width:100%;max-height:70vh;object-fit:contain}
    small{font:15px monospace}
    h2{font-size:42px;margin:13px 0 20px}p{overflow-wrap:anywhere;white-space:pre-line}
    .info p{margin:24px 0 16px}
    article[hidden]{display:none}
    @media(max-width:800px){article{grid-template-columns:minmax(0,1fr);gap:24px;padding:30px 0}
    nav a{margin-left:0}h1{font-size:49px}h2{font-size:34px}header{padding-block:28px}video,img{max-height:58vh}}
  </style>
  <header><h1>Longhouse</h1>
    <p>These examples use scripted conversations in the Longhouse web and iOS apps.</p></header>
  <nav>${["All", "Films", "Loops", "Posters"].map((item, i) => `<button aria-pressed="${!i}">${item}</button>`).join("")}
    <a download href="Captions.txt">↓ All captions</a></nav>
  <main>${panels}</main>
  <script>
  const each=(s,fn)=>document.querySelectorAll(s).forEach(fn);
  each('nav button',tab=>tab.onclick=()=>{
    each('nav button',b=>b.setAttribute('aria-pressed',String(tab===b)));
    each('article',a=>{a.hidden=tab.textContent!=='All'&&tab.textContent!==a.dataset.group;if(a.hidden)a.querySelector('video')?.pause()});
  });
  each('video',v=>{
    const play=v.closest('article').querySelector('[data-action=play]');
    play.onclick=()=>v.paused?v.play():v.pause();
    v.onclick=()=>{if(!v.controls)v.play()};
    v.onplay=()=>{
      each('video',u=>{if(u!==v)u.pause()});
      v.controls=true;
      play.textContent='Pause';
    };
    v.onpause=()=>{play.textContent='Play'};
    v.onended=()=>{v.controls=false;v.load()};
  });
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

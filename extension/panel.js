// IDM-style quality menu, shared by the icon on video players and the toolbar popup:
// only the qualities of the video ("MP4 1920x1080 (275.0 MB)"), nothing technical.
// Picking one opens Download Manager's "Download File Info" window.
const MG_CSS = `
.mg-panel { font: 13px "Segoe UI", sans-serif; color: #e8e8e8; background: #202124; text-align: left;
            border: 1px solid #3a3b3e; border-radius: 6px; overflow: hidden; }
.mg-head { padding: 7px 12px; font-weight: 600; font-size: 12px; color: #c9c9c9; background: #2a2b2e;
           border-bottom: 1px solid #3a3b3e; }
.mg-item { display: block; width: 100%; padding: 7px 12px; border: 0; background: none; color: inherit;
           font: inherit; text-align: left; cursor: pointer; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.mg-item:hover { background: #2f6fd0; color: #fff; }
.mg-note { padding: 9px 12px; color: #a8a8a8; font-size: 12px; }
.mg-busy::before { content: ""; display: inline-block; width: 10px; height: 10px; margin-right: 8px; vertical-align: -1px;
                   border: 2px solid #666; border-top-color: #4b8bf5; border-radius: 50%; animation: mg-spin .8s linear infinite; }
@keyframes mg-spin { to { transform: rotate(360deg); } }
.mg-foot { display: flex; justify-content: flex-end; padding: 5px 10px; border-top: 1px solid #3a3b3e; }
.mg-link { font: 12px "Segoe UI", sans-serif; color: #8fb6ee; background: none; border: 0; cursor: pointer; padding: 0; }
.mg-link:hover { text-decoration: underline; }
[hidden] { display: none !important; }
`;

function mgEl(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text != null) e.textContent = text;
  return e;
}

const MG_SHORT_CLIP = 60;   // seconds: ads and previews are not offered

// What the page tells about a <video>: its poster and address, and on TikTok and Instagram
// the address of its own page (both play blob: addresses from feeds the site extractor
// cannot read).
function mgVideoFacts(v) {
  return { poster: v.poster, currentSrc: v.currentSrc, page: mgVideoPage(v) };
}

function mgVideoPage(v) {
  const host = location.hostname;
  if (/(^|\.)tiktok\.com$/.test(host)) {   // the player's wrapper is "xgwrapper-0-<video id>"
    const id = v.closest("[id^='xgwrapper-']")?.id.match(/-(\d{15,})$/);
    return id ? `https://www.tiktok.com/@/video/${id[1]}` : "";
  }
  if (/(^|\.)instagram\.com$/.test(host)) {   // feed: the post's own link; reels and posts: the address
    const post = /\/(?:p|reels?|tv)\/([\w-]+)/;
    const link = v.closest("article")?.querySelector("a[href*='/p/'], a[href*='/reel/']")?.getAttribute("href");
    const code = link?.match(post)?.[1] || location.pathname.match(post)?.[1];
    return code ? `https://www.instagram.com/p/${code}/` : "";
  }
  return "";
}

// What ties a video (mgVideoFacts) to its stream: long numbers in its poster and address
// (Twitter: ext_tw_video_thumb/<id>/… and ext_tw_video/<id>/…), its own address when it
// plays a file directly, or its own page.
function mgVideoHint(v) {
  if (!v) return null;
  const src = /^https?:/.test(v.currentSrc || "") ? v.currentSrc.split(/[?#]/)[0] : "";
  const ids = [...new Set(`${v.poster || ""} ${src}`.match(/\d{8,}/g) || [])];
  return ids.length || src || v.page ? { ids, src, page: v.page || "" } : null;
}

// Collects the qualities of everything playing on the page, best first. With a hint, only
// that video: its own page when known, else its streams when any of them is listed (pages
// like Twitter play many).
async function mgCollect(tabId, hint) {
  const ask = (id) => chrome.runtime.sendMessage({ cmd: "probe", tabId, id }).catch(() => ({ error: "x" }));
  if (hint?.page) {
    const id = "page|" + hint.page;
    const r = await ask(id);
    if (!r.error && r.options?.length) return mgOptions([{ id, r }]);
  }
  let { items = [] } = await chrome.runtime.sendMessage({ cmd: "list", tabId });
  const mine = hint ? items.filter((x) => x.id === hint.src || hint.ids.some((n) => x.id.includes(n))) : [];
  if (mine.length) items = mine;
  const probeAll = (list) => Promise.all(list.map(async (item) => ({ id: item.id, r: await ask(item.id) })));
  // Playlists first: a master playlist lists its variants itself, so those are not analysed
  // separately (that would read the video stream and take long).
  let results = await probeAll(items.filter((x) => x.master));
  const covered = new Set(results.flatMap(({ id, r }) => (r.variants || []).filter((v) => v !== id)));
  results.push(...await probeAll(items.filter((x) => !x.master && x.kind !== "File" && !covered.has(x.id))));
  results.push(...await probeAll(items.filter((x) => x.kind === "File")));
  // The video the user pointed at is offered even when short.
  results = results.filter(({ r }) => !r.error && r.options?.length && (mine.length || !(r.duration && r.duration < MG_SHORT_CLIP)));
  if (!results.length) {
    const r = await ask("page");   // nothing on the network (YouTube & co.): the site extractor
    if (!r.error && r.options?.length) results.push({ id: "page", r });
  }
  return mgOptions(results);
}

// The qualities of the analysed streams, each label once, best first.
function mgOptions(results) {
  const seen = new Set();
  const options = [];
  for (const { id, r } of results) {
    for (const option of r.options) {
      if (seen.has(option.label)) continue;
      seen.add(option.label);
      options.push({ id, option: { ...option, title: r.title || "" } });
    }
  }
  return options.sort((a, b) => (!!a.option.audio - !!b.option.audio) || (b.option.height || 0) - (a.option.height || 0));
}

// onPicked: called after a quality was sent (the in-page menu closes itself then).
async function mgRenderPanel(root, tabId, onPicked, hint) {
  root.textContent = "";
  root.append(mgEl("div", "mg-head", "Download this video"));
  const busy = mgEl("div", "mg-note mg-busy", "Looking for the video…");
  root.append(busy);
  let options = [];
  try {
    options = await mgCollect(tabId, hint);
  } catch {}
  busy.remove();
  if (!options.length) {
    root.append(mgEl("div", "mg-note", "No downloadable video was found. Start the video and try again."));
    return;
  }
  for (const { id, option } of options) {
    const item = mgEl("button", "mg-item", option.label);
    item.title = option.label;
    item.onclick = async () => {
      item.disabled = true;
      await chrome.runtime.sendMessage({ cmd: "download", tabId, id, option }).catch(() => {});
      onPicked?.();
    };
    root.append(item);
  }
}

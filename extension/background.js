// Watches network traffic for media (HLS/DASH manifests, direct video/audio files),
// keeps a per-tab list and sends chosen items to the Download Manager app on 127.0.0.1.
const APP = "http://127.0.0.1:47821";
importScripts("settings.js");

const MANIFEST_RE = /\.(m3u8|mpd|f4m)(\?|#|$)/i;
const FILE_RE = /\.(mp4|webm|mkv|flv|mov|m4v|avi|3gp|mp3|m4a|ogg|opus|wav|flac)(\?|#|$)/i;
// Pieces of a stream — useless on their own, the manifest is what gets downloaded
const SEGMENT_RE = /\.(ts|m4s|m4f|aac|vtt|webvtt|key)(\?|#|$)|[/_.-](seg|segment|frag|fragment|chunk)[-_]?\d+/i;
const MANIFEST_CT = /mpegurl|dash\+xml|f4m/i;
const MEDIA_CT = /^(video|audio)\//i;
const SKIP_CT = /^(text\/html|text\/css|image\/|font\/|application\/(javascript|json))/i;
const SKIP_HOST = /(^|\.)googlevideo\.com$/i;   // YouTube's split streams; use "Download this page"
const MIN_FILE_SIZE = 512 * 1024;

const sentHeaders = new Map();   // requestId -> {referer, user-agent}

chrome.webRequest.onSendHeaders.addListener((d) => {
  if (d.tabId < 0) return;
  const h = {};
  for (const { name, value } of d.requestHeaders || []) {
    const n = name.toLowerCase();
    if (n === "referer" || n === "user-agent") h[n] = value;
  }
  sentHeaders.set(d.requestId, h);
  if (sentHeaders.size > 3000) sentHeaders.delete(sentHeaders.keys().next().value);
}, { urls: ["<all_urls>"] }, ["requestHeaders", "extraHeaders"]);

chrome.webRequest.onHeadersReceived.addListener((d) => {
  const sent = sentHeaders.get(d.requestId) || {};
  sentHeaders.delete(d.requestId);
  if (d.tabId < 0 || d.statusCode >= 400) return;

  const header = (n) => (d.responseHeaders.find((h) => h.name.toLowerCase() === n) || {}).value || "";
  const ct = header("content-type").split(";")[0].trim();
  if (SKIP_CT.test(ct)) return;
  let url;
  try { url = new URL(d.url); } catch { return; }
  if (SKIP_HOST.test(url.hostname)) return;

  const isManifest = MANIFEST_CT.test(ct) || MANIFEST_RE.test(url.pathname);
  let size = 0;
  if (!isManifest) {
    if (SEGMENT_RE.test(url.pathname) || /mp2t/i.test(ct)) return;
    // Instagram/Facebook play DASH tracks in byte ranges: one silent piece, never the video
    if (url.searchParams.has("bytestart")) return;
    if (!MEDIA_CT.test(ct) && !FILE_RE.test(url.pathname)) return;
    const range = header("content-range").match(/\/(\d+)$/);
    size = range ? Number(range[1]) : Number(header("content-length")) || 0;
    if (size && size < MIN_FILE_SIZE) return;
  }
  const ext = (url.pathname.match(MANIFEST_RE) || [])[1]?.toLowerCase();
  addItem(d.tabId, {
    id: url.origin + url.pathname,   // the query usually holds changing tokens
    url: d.url,
    kind: isManifest ? (ext === "mpd" || /dash/i.test(ct) ? "DASH" : ext === "f4m" ? "HDS" : "HLS") : "File",
    type: ct,
    size,
    referer: sent.referer || "",
    userAgent: sent["user-agent"] || navigator.userAgent,
  });
  // A moment later: the player's copy of a playlist (hook.js) arrives first
  setTimeout(() => warm(d.tabId, url.origin + url.pathname), 400);
}, { urls: ["<all_urls>"] }, ["responseHeaders"]);

// --- per-tab storage (session storage survives service-worker restarts) ---
let chain = Promise.resolve();   // serializes read-modify-write of the lists
const key = (tabId) => "tab" + tabId;

function addItem(tabId, item) {
  chain = chain.then(async () => {
    const items = (await chrome.storage.session.get(key(tabId)))[key(tabId)] || [];
    const i = items.findIndex((x) => x.id === item.id);
    if (i >= 0) {
      if (item.weak) return;   // a manifest copy never overrides what the network listener saw
      items[i] = { ...items[i], ...item, size: item.size || items[i].size };
    } else items.push(item);
    const kept = items.slice(-60);
    await chrome.storage.session.set({ [key(tabId)]: kept });
    chrome.action.setBadgeText({ tabId, text: String(kept.length) });
    chrome.action.setBadgeBackgroundColor({ tabId, color: "#2f7de1" });
  }).catch(() => {});
}

const manifestKey = (tabId, id) => `mf:${tabId}:${id}`;

function clearTab(tabId) {
  warmed.delete(tabId);
  chain = chain.then(async () => {
    const stale = Object.keys(await chrome.storage.session.get(null)).filter((k) => k.startsWith(`mf:${tabId}:`));
    await chrome.storage.session.remove([key(tabId), ...stale]);
  }).catch(() => {});
  chrome.action.setBadgeText({ tabId, text: "" }).catch(() => {});
}

chrome.webNavigation.onCommitted.addListener((d) => { if (d.frameId === 0) clearTab(d.tabId); });
chrome.tabs.onRemoved.addListener(clearTab);

// --- sending to the app ---
async function collectCookies(urls) {
  const seen = new Map();
  for (const u of urls) {
    if (!/^https?:/.test(u || "")) continue;
    let cookies;
    try {
      // partitionKey {} = every partition too: players in iframes keep their cookies (e.g.
      // Cloudflare's cf_clearance) in a store partitioned by the top-level site
      cookies = await chrome.cookies.getAll({ url: u, partitionKey: {} });
    } catch {
      cookies = await chrome.cookies.getAll({ url: u });   // browsers without partitioned cookies
    }
    for (const c of cookies) seen.set(`${c.domain}|${c.path}|${c.name}`, c);
  }
  return [...seen.values()].map((c) => ({
    domain: c.domain, path: c.path, secure: c.secure,
    expirationDate: c.expirationDate || 0, name: c.name, value: c.value,
  }));
}

// Starts the app through the native messaging host (native_host.py) and waits until it answers.
// Shared, so several panels/probes asking at once start it only once.
let launching = null;

function launchApp() {
  launching ??= (async () => {
    let reply;
    try {
      reply = await chrome.runtime.sendNativeMessage("com.ercanworks.downloadmanager", { cmd: "start" });
    } catch (e) {
      throw new Error(`Download Manager is not running and could not be started (${e.message || e}). Start Download Manager once so that it can register itself.`);
    }
    if (reply && reply.ok === false) throw new Error("Download Manager could not be started.");
    for (let i = 0; i < 60; i++) {   // up to 15 s
      await new Promise((r) => setTimeout(r, 250));
      try {
        if ((await fetch(APP + "/ping")).ok) return;
      } catch {}
    }
    throw new Error("Download Manager was started but does not answer.");
  })().finally(() => { launching = null; });
  return launching;
}

// launch: false = only if the app is already running (background analysis never starts it).
async function post(path, payload, launch = true) {
  const cookies = await collectCookies([payload.url, payload.page_url]);
  const send = () => fetch(APP + path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ ...payload, cookies }),
  });
  let res;
  try {
    res = await send();
  } catch (e) {
    if (!launch) throw e;
    await launchApp();
    res = await send();
  }
  if (!res.ok) throw new Error("App answered HTTP " + res.status);
  return res.json();
}

const sendToApp = (payload) => post("/add", payload);

async function getItems(tabId) {
  const items = (await chrome.storage.session.get(key(tabId)))[key(tabId)] || [];
  // Master playlists first (they list every quality and make their variants unnecessary to
  // analyse), then other playlists, then the largest files.
  const copies = await chrome.storage.session.get(items.map((x) => manifestKey(tabId, x.id)));
  const master = (x) => !!copies[manifestKey(tabId, x.id)] || /master/i.test(x.id);
  return items.map((x) => ({ ...x, master: master(x) }))
    .sort((a, b) => b.master - a.master || (a.kind === "File") - (b.kind === "File") || b.size - a.size);
}

// What the app needs to analyze/download an item ("page" = the tab itself, via the site
// extractor; "page|<address>" = another page, e.g. the TikTok video playing in the feed)
async function requestFor(tabId, id) {
  const tab = await chrome.tabs.get(tabId);
  if (id === "page" || id.startsWith("page|")) {
    const url = id.slice(5) || tab.url;
    return { url, kind: "page", page_url: url, title: "", referer: "", user_agent: navigator.userAgent };
  }
  const item = (await getItems(tabId)).find((x) => x.id === id);
  if (!item) throw new Error("This stream is no longer listed — reload the page.");
  const mk = manifestKey(tabId, id);
  const copy = (await chrome.storage.session.get(mk))[mk];
  return {
    url: item.url, kind: "media", stream: item.kind, page_url: tab.url, title: tab.title || "",
    referer: item.referer || tab.url, user_agent: item.userAgent, known_size: item.size || null,
    // The player's copy of the master playlist, for URLs that work only once
    ...(copy ? { manifest: copy.text, manifest_url: copy.url } : {}),
  };
}

// url -> Promise of the analysis. Streams are analysed as soon as they are seen (warm), so
// the quality menu is ready when it opens, like IDM's. A playlist copy is a separate key:
// the analysis with it may work where the one without it got 403.
const probes = new Map();

// --- YouTube: the qualities straight from the page ---
// The player already holds every format with its resolution, codec and exact size, so the
// menu needs no analysis (like IDM). yt-dlp still does the download (it unlocks the addresses).
const YT_PAGE = /^https:\/\/(www\.|m\.)?youtube\.com\/(watch|shorts\/)/;

function ytPlayerData() {   // runs in the page (world: MAIN)
  const u = new URL(location.href);
  const want = u.searchParams.get("v") || u.pathname.split("/shorts/")[1]?.split("/")[0];
  const players = [...document.querySelectorAll("#movie_player, #shorts-player")];
  const responses = [...players.map((p) => { try { return p.getPlayerResponse?.(); } catch { return null; } }), window.ytInitialPlayerResponse];
  const r = responses.find((x) => x?.videoDetails?.videoId === want);
  if (!r || r.videoDetails.isLive || !r.streamingData) return null;
  const sd = r.streamingData;
  return {
    title: r.videoDetails.title || "",
    duration: Number(r.videoDetails.lengthSeconds) || 0,
    formats: [...(sd.formats || []), ...(sd.adaptiveFormats || [])].map((f) => ({
      itag: f.itag, mime: f.mimeType || "", width: f.width || 0, height: f.height || 0,
      size: Number(f.contentLength) || 0, bitrate: f.averageBitrate || f.bitrate || 0, drm: !!f.drmFamilies, drc: !!f.isDrc, channels: f.audioChannels || 0,
    })),
  };
}

const CODEC_NAMES = { avc1: "H.264", avc3: "H.264", hvc1: "H.265", hev1: "H.265", vp09: "VP9", vp9: "VP9", vp8: "VP8", av01: "AV1" };

function sizeText(n) {
  if (n >= 1024 ** 3) return (n / 1024 ** 3).toFixed(2) + " GB";
  if (n >= 1024 ** 2) return (n / 1024 ** 2).toFixed(1) + " MB";
  return (n / 1024).toFixed(1) + " KB";
}

// Same choices and labels as the app's analysis: one option per resolution (MP4 preferred,
// then the highest bitrate) + MP3; "MP4 1920x1080 H.264 (52.3 MB)".
function ytOptions(data) {
  const fmts = data.formats.filter((f) => !f.drm).map((f) => {
    let [, type, ext, codecs] = f.mime.match(/^(\w+)\/(\w+);\s*codecs="([^"]*)"/) || [];
    if (type === "audio" && ext === "mp4") ext = "m4a";   // yt-dlp's name for it ("ba[ext=m4a]")
    const sizeOf = f.size || (f.bitrate && data.duration ? f.bitrate / 8 * data.duration : 0);
    return { ...f, type, ext, codecs: codecs || "", approx: !f.size, sizeOf };
  }).filter((f) => f.type);
  // Stereo AAC/Opus as yt-dlp picks them (not the surround or loudness-reduced copies).
  const audios = fmts.filter((f) => f.type === "audio" && !f.drc && f.channels <= 2 && /^(mp4a|opus)/.test(f.codecs));
  const bestAudio = (ext) => audios.filter((a) => !ext || a.ext === ext).sort((a, b) => b.bitrate - a.bitrate)[0];
  const byHeight = new Map();
  for (const f of fmts.filter((f) => f.type === "video" && f.height)) {
    const old = byHeight.get(f.height);
    const rank = (x) => [x.ext === "mp4", x.bitrate];
    if (!old || rank(f)[0] > rank(old)[0] || (rank(f)[0] === rank(old)[0] && f.bitrate > old.bitrate)) byHeight.set(f.height, f);
  }
  const options = [...byHeight.values()].sort((a, b) => b.height - a.height).map((f) => {
    const muxed = /,/.test(f.codecs);   // old single-file formats carry their own audio
    const audio = muxed ? null : bestAudio(f.ext === "mp4" ? "m4a" : null) || bestAudio();
    const size = f.sizeOf + (audio ? audio.sizeOf : 0);
    const codec = CODEC_NAMES[f.codecs.split(".")[0].toLowerCase()] || "";
    const h = f.height;
    const selector = muxed ? `${f.itag}/b[height<=${h}]`
      : `${f.itag}+${f.ext === "mp4" ? "ba[ext=m4a]/" + f.itag + "+" : ""}ba/bv*[height<=${h}]+ba/b[height<=${h}]`;
    return {
      label: `MP4 ${f.width}x${h}${codec ? " " + codec : ""}${size ? ` (${f.approx || audio?.approx ? "~" : ""}${sizeText(size)})` : ""}`,
      selector, height: h, size: size || null, ext: "mp4",
    };
  });
  const a = bestAudio();
  if (a) options.push({ label: `MP3 audio${a.sizeOf ? ` (~${sizeText(a.sizeOf)})` : ""}`, selector: null, audio: true, size: a.sizeOf || null, ext: "mp3" });
  return options;
}

async function ytProbe(tabId) {
  const tab = await chrome.tabs.get(tabId);
  if (!YT_PAGE.test(tab.url || "")) return null;
  const [res] = await chrome.scripting.executeScript({ target: { tabId }, world: "MAIN", func: ytPlayerData }).catch(() => []);
  const data = res?.result;
  if (!data?.formats?.length) return null;
  const options = ytOptions(data);
  if (!options.length) return null;
  return { title: data.title, duration: data.duration, live: false, options, variants: [], via: "youtube-page" };
}

// The menu came from the page, but the download needs yt-dlp's addresses: the app finds them
// while the user picks a quality, so the download starts at once (it waits for this analysis
// instead of starting its own). Once per video while the app keeps it (an hour).
const prefetched = new Map();   // url -> time asked

async function prefetch(tabId) {
  const req = await requestFor(tabId, "page").catch(() => null);
  if (!req || Date.now() - (prefetched.get(req.url) || 0) < 50 * 60 * 1000) return;
  prefetched.set(req.url, Date.now());
  if (prefetched.size > 80) prefetched.delete(prefetched.keys().next().value);
  post("/probe", req, false).then((r) => r?.error && prefetched.delete(req.url), () => prefetched.delete(req.url));
}

async function probe(tabId, id, launch = true) {
  if (id === "page") {
    const quick = await ytProbe(tabId).catch(() => null);
    if (quick) {
      prefetch(tabId);
      return quick;
    }
  }
  const req = await requestFor(tabId, id);
  const k = (req.manifest ? "copy|" : "") + req.url;
  if (!probes.has(k)) {
    const p = post("/probe", req, launch).then((r) => {
      if (r.error) probes.delete(k);
      return r;
    }, (e) => {
      probes.delete(k);
      throw e;
    });
    probes.set(k, p);
    if (probes.size > 80) probes.delete(probes.keys().next().value);
  }
  return probes.get(k);
}

const warmed = new Map();   // tabId -> streams analysed in the background since the page opened

async function warm(tabId, id) {
  const n = warmed.get(tabId) || 0;
  if (n >= 12) return;   // pages full of previews: the rest waits for the menu
  // A variant of a master playlist on the page is covered by the master's analysis.
  const items = await getItems(tabId).catch(() => []);
  const item = items.find((x) => x.id === id);
  if (!item || (!item.master && item.kind !== "File" && items.some((x) => x.master))) return;
  warmed.set(tabId, n + 1);
  probe(tabId, id, false).catch(() => {});
}

const handlers = {
  async manifest(msg, tabId, sender) {
    let url;
    try { url = new URL(msg.url); } catch { return {}; }
    if (tabId == null || tabId < 0 || !/^https?:$/.test(url.protocol)) return {};
    const id = url.origin + url.pathname;
    const dash = /<MPD[\s>]/.test(msg.text.slice(0, 3000));
    if (/#EXT-X-STREAM-INF/.test(msg.text)) {
      await chrome.storage.session.set({ [manifestKey(tabId, id)]: { url: msg.url, text: msg.text } });
    }
    // Also lists manifests the network listener missed (e.g. served with a fake image type)
    addItem(tabId, {
      id, url: msg.url, kind: dash ? "DASH" : "HLS", type: "", size: 0, weak: true,
      referer: msg.frame || sender.url || "", userAgent: navigator.userAgent,
    });
    await chain;
    warm(tabId, id);
    return {};
  },
  // A video started playing: sites whose streams are not on the list (YouTube & co.) are
  // analysed through the page itself, ahead of the menu.
  async playing(_msg, tabId) {
    await new Promise((r) => setTimeout(r, 1500));
    if (!(await getItems(tabId)).length) warm(tabId, "page");
    return {};
  },
  async list(_msg, tabId) {
    return { items: await getItems(tabId) };
  },
  probe: (msg, tabId) => probe(tabId, msg.id),
  async download(msg, tabId) {
    const req = await requestFor(tabId, msg.id);
    const option = msg.option || {};
    // Series downloads go straight into the main download queue (no dialog); a quality
    // picked in the menu opens "Download File Info", like IDM.
    const series = !!msg.series;
    const confirm = !series && !msg.title;
    if (msg.title) req.title = msg.title;
    else if (option.title) req.title = option.title;
    if (confirm && option.height && !option.audio) req.title += ` (${option.height}p)`;
    // How to find the stream again if its address expires (the page plays it again).
    const refresh = msg.refresh || (req.kind === "media"
      ? { page: req.page_url, quality: option.audio ? "audio" : String(option.height || "best") } : null);
    await sendToApp({
      ...req, selector: option.selector || null, audio: !!option.audio, impersonate: !!option.impersonate,
      height: option.height || null, confirm, queue: series, label: option.label || "", size: option.size || null, ext: option.ext || "",
      refresh, ...(msg.dir ? { dir: msg.dir } : {}),
    });
    return { ok: true };
  },
  // Series runner: a fresh address for a download waiting in the queue (or none).
  async refreshed(msg) {
    if (msg.failed) {
      await post("/series/refreshed", { id: msg.downloadId, failed: true, url: "" }, false).catch(() => {});
      return {};
    }
    const req = await requestFor(msg.tabId, msg.id);
    const option = msg.option || {};
    await post("/series/refreshed", {
      ...req, id: msg.downloadId, selector: option.selector || null, impersonate: !!option.impersonate,
    }, false);
    return {};
  },
  // The series downloader is a window of the app.
  async openSeries() {
    const open = () => fetch(APP + "/series", { method: "POST" });
    try {
      await open();
    } catch {
      await launchApp();
      await open();
    }
    return {};
  },
  // The app's series window started a run: its runner page works in a window of its own.
  async openRunner(_msg, tabId) {
    await chrome.windows.create({ url: chrome.runtime.getURL("runner.html"), focused: false, width: 520, height: 420 });
    if (tabId != null) chrome.tabs.remove(tabId).catch(() => {});
    return {};
  },
  // Series runner: forget the previous episode's streams before opening the next one.
  async clear(_msg, tabId) {
    clearTab(tabId);
    await chain;
    return {};
  },
  // Episode pages opened by the series runner are taken out of the browser history.
  async forget(msg) {
    if (!chrome.history) return {};
    for (const url of new Set(msg.urls || [])) {
      if (/^https?:/i.test(url || "")) await chrome.history.deleteUrl({ url }).catch(() => {});
    }
    return {};
  },
  async bypass(msg) {
    bypassed.set(msg.url, Date.now());
    return {};
  },
  async jobs() {
    try {
      return await (await fetch(APP + "/jobs")).json();   // never starts the app just to show progress
    } catch {
      return { jobs: [] };
    }
  },
  async ping() {
    try {
      return { ok: (await fetch(APP + "/ping")).ok };
    } catch {
      return { ok: false };
    }
  },
};

chrome.runtime.onMessage.addListener((msg, sender, reply) => {
  const handler = handlers[msg.cmd];
  if (!handler) return;
  // The popup names the tab; the in-page button is the tab itself (also from inside iframes)
  const tabId = msg.tabId ?? sender.tab?.id;
  handler(msg, tabId, sender).then(reply, (e) => reply({ ok: false, error: String(e.message || e) }));
  return true;
});

// --- right-click menu ---
chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.create({
    id: "download-manager", title: "Download with Download Manager", contexts: ["link", "video", "audio", "page"],
  });
  chrome.contextMenus.create({ id: "mg-all", title: "Download all links with Download Manager", contexts: ["page", "link"] });
  chrome.contextMenus.create({ id: "mg-selected", title: "Download selected links with Download Manager", contexts: ["selection"] });
});

// Runs in the page: its links (only those inside the selection when asked), with their text.
function pageLinks(selectedOnly) {
  const sel = getSelection();
  const out = [];
  for (const a of document.querySelectorAll("a[href]")) {
    if (selectedOnly && !(sel && sel.rangeCount && sel.containsNode(a, true))) continue;
    if (/^https?:/i.test(a.href)) out.push({ url: a.href, text: (a.textContent || "").trim().slice(0, 200) });
  }
  // Selected text that is an address but not a link.
  if (selectedOnly && sel) for (const m of String(sel).match(/https?:\/\/[^\s"'<>]+/g) || []) out.push({ url: m, text: "" });
  return out;
}

// IDM's "Download all links" / "Download selected links": the app shows a list to pick from.
async function sendLinks(info, tab, selectedOnly) {
  const frames = info.frameId ? [info.frameId] : undefined;
  const results = await chrome.scripting.executeScript({
    target: { tabId: tab.id, ...(frames ? { frameIds: frames } : { allFrames: !selectedOnly }) },
    func: pageLinks, args: [selectedOnly],
  });
  const links = results.flatMap((r) => r.result || []);
  if (!links.length) throw new Error("no links");
  // Cookies of the hosts the links point to (at most 30 hosts).
  const origins = [...new Set(links.map((l) => { try { return new URL(l.url).origin + "/"; } catch { return ""; } }).filter(Boolean))].slice(0, 30);
  if (!(await appReady())) throw new Error("app not running");
  // Not post(): it would replace these cookies with the page's own.
  const res = await fetch(APP + "/links", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      page_url: info.pageUrl || tab.url, title: tab.title || "", user_agent: navigator.userAgent,
      cookies: await collectCookies([info.pageUrl || tab.url, ...origins]), links,
    }),
  });
  if (!res.ok) throw new Error("app refused");
}

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  if (info.menuItemId === "mg-all" || info.menuItemId === "mg-selected") {
    try {
      await sendLinks(info, tab, info.menuItemId === "mg-selected");
    } catch (e) {
      chrome.notifications.create({
        type: "basic", iconUrl: "icons/128.png", title: "Download Manager",
        message: String(e.message) === "no links" ? "No links were found." : "Download Manager could not be started.",
      });
    }
    return;
  }
  let url = info.srcUrl || info.linkUrl || info.pageUrl;
  const page = /^(blob|data):/.test(url) || (!info.srcUrl && !info.linkUrl);
  if (/^(blob|data):/.test(url)) url = info.pageUrl;   // MSE players: let the site extractor handle the page
  const base = { url, page_url: info.pageUrl, referer: info.pageUrl, user_agent: navigator.userAgent };
  try {
    if (page || MANIFEST_RE.test(url)) {
      // A page or a stream: the video at the best quality, confirmed in "Download File Info".
      await sendToApp({ ...base, kind: page ? "page" : "media", stream: page ? "" : "HLS", title: tab?.title || "", confirm: true });
    } else {
      await post("/capture", base);   // a link or a file: like a download from the browser
    }
  } catch {
    chrome.notifications.create({
      type: "basic", iconUrl: "icons/128.png", title: "Download Manager",
      message: "Download Manager could not be started.",
    });
  }
});


// --- taking over the browser's downloads (IDM behaviour) ---
// File types IDM takes over by default.
const CAPTURE_EXT = new Set(("3gp 7z aac ace aif apk arj asf avi bin bz2 doc docx exe gz gzip img iso lzh m4a m4v " +
  "mkv mov mp3 mp4 mpa mpe mpeg mpg msi msu ogg ogv pdf plj pps ppt pptx qt r00 r01 ra rar rm rmvb sea sit sitx " +
  "tar tif tiff wav webm wma wmv xls xlsx xz z zip").split(" "));
const CAPTURE_MIME = /^(application\/(zip|x-zip|x-rar|vnd\.rar|x-7z|x-msdownload|x-msi|x-iso9660|pdf|gzip|x-tar)|video\/|audio\/)/i;
const bypassed = new Map();   // url -> time of an Alt+click (that download stays in the browser)
const decided = new Set();
const taking = new Map();   // download id -> takeover (Save As must wait for it; true = went to the app)

const extOf = (name) => ((String(name).split(/[\\/]/).pop().match(/\.([a-z0-9]{1,5})$/i) || [])[1] || "").toLowerCase();
const urlExt = (url) => { try { return extOf(decodeURIComponent(new URL(url).pathname)); } catch { return ""; } };

function wanted(d, filename) {
  if (!/^https?:/i.test(d.finalUrl || d.url) || d.byExtensionId) return null;
  for (const [url, at] of bypassed) if (Date.now() - at > 15000) bypassed.delete(url);
  if (bypassed.has(d.url) || bypassed.has(d.finalUrl)) return false;
  const ext = extOf(filename || "") || urlExt(d.finalUrl || d.url);
  if (ext) return CAPTURE_EXT.has(ext);
  return CAPTURE_MIME.test(d.mime || "") ? true : null;   // null: wait for the file name
}

// Sites whose downloads stay in the browser (the app's Options; also offered after two
// cancelled downloads from one site). Read from the app, at most once a minute.
let rules = { exceptions: [], at: 0 };
async function exceptions() {
  if (Date.now() - rules.at > 60000) {
    try {
      const r = await fetch(APP + "/rules");
      if (r.ok) rules = { exceptions: (await r.json()).exceptions || [], at: Date.now() };
    } catch {}   // app not running: the last list (or none) applies
  }
  return rules.exceptions;
}

const hostOf = (u) => { try { return new URL(u).hostname.toLowerCase(); } catch { return ""; } };

// Same rule as the app: a name covers its subdomains, "*" stands for anything.
function siteExcepted(patterns, host) {
  return patterns.some((p) => {
    p = String(p).trim().toLowerCase().replace(/^www\./, "");
    if (!p) return false;
    if (!p.includes("*")) return host === p || host.endsWith("." + p);
    const re = new RegExp("^" + p.split("*").map((s) => s.replace(/[.+?^${}()|[\]\\]/g, "\\$&")).join(".*") + "$");
    return re.test(host);
  });
}

async function excepted(d) {
  const list = await exceptions();
  return [d.referrer, d.finalUrl, d.url].some((u) => u && siteExcepted(list, hostOf(u).replace(/^www\./, "")));
}

async function appReady() {
  try {
    if ((await fetch(APP + "/ping")).ok) return true;
  } catch {}
  try {
    await launchApp();
    return true;
  } catch {
    return false;
  }
}

// Returns true when the download went to the app (the browser's copy is cancelled).
function takeOver(d, filename) {
  if (decided.has(d.id)) return taking.get(d.id) || Promise.resolve(false);
  decided.add(d.id);
  const p = takeOverNow(d, filename);
  taking.set(d.id, p);
  return p;
}

async function takeOverNow(d, filename) {
  if (await excepted(d)) return false;
  // Hold the browser's copy while Download Manager starts; if it cannot, the browser goes on.
  await chrome.downloads.pause(d.id).catch(() => {});
  if (!(await appReady())) {
    chrome.downloads.resume(d.id).catch(() => {});
    return false;
  }
  await chrome.downloads.cancel(d.id).catch(() => {});
  chrome.downloads.erase({ id: d.id }).catch(() => {});
  const url = d.finalUrl || d.url;
  try {
    await post("/capture", {
      url, filename: filename || "", referer: d.referrer || "", page_url: d.referrer || "",
      user_agent: navigator.userAgent, size: d.totalBytes > 0 ? d.totalBytes : d.fileSize > 0 ? d.fileSize : null,
    });
  } catch {}
  return true;
}

// Older installs lack the "downloads" permission until the extension is reloaded.
if (chrome.downloads) {
chrome.downloads.onCreated.addListener(async (d) => {
  if (d.state !== "in_progress" || !(await mgGetSettings()).captureDownloads) return;
  const w = wanted(d, d.filename);
  if (w === true) takeOver(d, d.filename);
  else if (w === false) decided.add(d.id);
});

// Chrome asks for the file name (Content-Disposition already applied) and waits for the answer
// before it shows "Save As" or starts writing: the reliable moment to take a download over.
// Links like https://host/download/abc?token=… have no extension in the address, so onCreated
// cannot decide, and with "Ask where to save each file" the Save As dialog came first.
chrome.downloads.onDeterminingFilename.addListener((d, suggest) => {
  (async () => {
    // onCreated may already be taking it over: answering before the cancel opens Save As.
    if (decided.has(d.id)) return (await taking.get(d.id)) === true;
    if (d.state !== "in_progress" || !(await mgGetSettings()).captureDownloads) return false;
    const w = wanted(d, d.filename);
    if (w === true) return await takeOver(d, d.filename);
    decided.add(d.id);
    return false;
  })().catch(() => false).then((taken) => {
    // A download taken over is already cancelled and erased: answering it is "Invalid downloadId".
    if (!taken) suggest();   // the browser keeps its own name
  });
  return true;   // answered asynchronously
});

// The name is often known only a moment later (Content-Disposition).
chrome.downloads.onChanged.addListener(async (delta) => {
  if (!delta.filename?.current || decided.has(delta.id)) return;
  if (!(await mgGetSettings()).captureDownloads) return;
  const [d] = await chrome.downloads.search({ id: delta.id });
  if (!d || d.state !== "in_progress") return;
  const w = wanted(d, delta.filename.current);
  if (w === true) takeOver(d, delta.filename.current);
  else decided.add(d.id);
});
}

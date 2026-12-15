// Series runner: takes the job started in Download Manager's series window, opens every episode
// URL in a worker window, starts its player, picks the real video among the streams it requests
// and queues it in Download Manager. Progress goes back to the app's window over the bridge.
const APP = "http://127.0.0.1:47821";
const SHORT_CLIP = 60;   // seconds; shorter = ad/preview

const timer = new Worker("timer.js");
const waiting = new Map();
let nextTimer = 0;
timer.onmessage = (e) => { waiting.get(e.data)?.(); waiting.delete(e.data); };
const sleep = (ms) => new Promise((r) => { const id = ++nextTimer; waiting.set(id, r); timer.postMessage({ id, ms }); });

let stopping = false;
let refreshing = false;  // after the episodes: only finding fresh addresses (Stop does not apply)
let lastReply = {};      // the app's last answer: {stop, refresh: [{id, info}], keep}
let worker = null;       // {windowId, tabId}
const rows = [];
let summaryText = "";
let learnedReport = null;

function fill(template, season, episode) {
  return template.replace(/\{(season|episode)(?::(\d+))?\}/g,
    (_, key, pad) => String(key === "season" ? season : episode).padStart(Number(pad) || 0, "0"));
}
function range(text) {
  const m = String(text).trim().match(/^(\d+)\s*(?:-\s*(\d*))?$/);
  const from = Number(m[1]);
  return { from, to: m[2] === undefined ? from : m[2] === "" ? Infinity : Number(m[2]) };
}
const pathOf = (url) => { try { return new URL(url).pathname.replace(/\/+$/, ""); } catch { return url; } };
const two = (n) => String(n).padStart(2, "0");

// --- reporting to the app ---
let reporting = Promise.resolve();
function report(extra = {}) {
  reporting = reporting.then(async () => {
    try {
      const body = { rows, summary: summaryText, ...extra };
      if (learnedReport) { body.learned = learnedReport; learnedReport = null; }
      const r = await (await fetch(APP + "/series/update", {
        method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
      })).json();
      lastReply = r;
      if (r.stop && !refreshing) stopping = true;
    } catch {}
  });
  return reporting;
}

function addRow(label, url) {
  const row = { label, url, text: "", cls: "" };
  rows.push(row);
  return (text, cls = "") => {
    row.text = text;
    row.cls = cls;
    document.getElementById("now").textContent = `${label}: ${text}`;
    report();
  };
}

// --- worker window ---
async function ensureWorker() {
  if (worker) {
    try { await chrome.tabs.get(worker.tabId); return; } catch { worker = null; }
  }
  const w = await chrome.windows.create({ url: "about:blank", focused: false, width: 760, height: 480, left: 40, top: 40 });
  worker = { windowId: w.id, tabId: w.tabs[0].id };
}

// The episode window usually sits behind other windows, where the browser reports the page as
// hidden: many players then never build themselves (no play button, no stream). In that one
// window only, every frame is told it is visible and focused, and animation frames, which a
// hidden page never gets, fall back to timers.
function seemVisible() {
  if (window.__mgVisible) return;
  window.__mgVisible = true;
  const def = (obj, name, value) => { try { Object.defineProperty(obj, name, { get: () => value, configurable: true }); } catch {} };
  def(Document.prototype, "visibilityState", "visible");
  def(Document.prototype, "hidden", false);
  def(Document.prototype, "webkitVisibilityState", "visible");
  def(Document.prototype, "webkitHidden", false);
  Document.prototype.hasFocus = () => true;
  for (const type of ["visibilitychange", "webkitvisibilitychange", "blur", "pagehide"]) {
    window.addEventListener(type, (e) => { if (e.target === window || e.target === document) e.stopImmediatePropagation(); }, true);
    document.addEventListener(type, (e) => e.stopImmediatePropagation(), true);
  }
  const raf = window.requestAnimationFrame.bind(window);
  window.requestAnimationFrame = (cb) => {
    let done = false;
    const run = (t) => { if (!done) { done = true; cb(t); } };
    setTimeout(() => run(performance.now()), 40);
    return raf(run);
  };
}

function makeVisible(tabId, frameId) {
  chrome.scripting?.executeScript({ target: { tabId, frameIds: [frameId] }, world: "MAIN", injectImmediately: true, func: seemVisible })
    .catch(() => {});
}

chrome.webNavigation.onCommitted.addListener((d) => {
  if (worker && d.tabId === worker.tabId) makeVisible(d.tabId, d.frameId);
});

// Pop-up/pop-under ads opened by the episode page are closed right away
chrome.tabs.onCreated.addListener((tab) => {
  if (worker && tab.id !== worker.tabId && (tab.openerTabId === worker.tabId || tab.windowId === worker.windowId)) {
    chrome.tabs.remove(tab.id).catch(() => {});
  }
});

function navigate(url) {
  return new Promise((resolve) => {
    let finished = false;
    const done = () => {
      if (finished) return;
      finished = true;
      chrome.tabs.onUpdated.removeListener(onUpdated);
      resolve();
    };
    const onUpdated = (id, info) => { if (id === worker.tabId && info.status === "complete") done(); };
    chrome.tabs.onUpdated.addListener(onUpdated);
    sleep(45000).then(done);
    chrome.tabs.update(worker.tabId, { url });
  });
}

function pick(options, quality) {
  if (quality === "audio") return options.find((o) => o.audio);
  const videos = options.filter((o) => !o.audio);
  if (quality === "best" || !videos.some((o) => o.height)) return videos[0];
  return videos.find((o) => o.height && o.height <= Number(quality)) || videos[videos.length - 1];
}

// Sites behind Cloudflare and the like answer the first visit with a check page (HTTP 403/503).
// It passes by itself after a few seconds, or the user ticks its box in the worker window.
const CHECK_TITLE = /just a moment|bir dakika|attention required|checking your browser|verify you are human|ddos-guard/i;

async function passCheck(log, play) {
  const checking = async () => {
    try { return CHECK_TITLE.test((await chrome.tabs.get(worker.tabId)).title || ""); } catch { return false; }
  };
  if (!(await checking())) return false;
  await chrome.windows.update(worker.windowId, { focused: true, width: 1100, height: 760 });
  log("The site checks the browser first. If it asks for it, complete the check in the episode window…", "learn");
  try {
    for (const until = Date.now() + 180000; Date.now() < until && !stopping;) {
      await sleep(2000);
      if (!(await checking())) {
        log("Check passed — opening the episode…");
        await sleep(1500);
        return true;
      }
    }
    return false;
  } finally {
    if (!play.learn) chrome.windows.update(worker.windowId, { width: 760, height: 480 }).catch(() => {});
  }
}

// --- one episode ---
// play: {learn: true}   → the user presses play; their clicks are recorded (returned as `clicks`)
//       {steps: [...]}  → the clicks learned earlier are replayed
//       {selector: "…"} → the play button given by hand (plus the usual ones)
async function grab(url, cfg, log, play) {
  let status = 0, netError = "";
  const onCompleted = (d) => { if (d.tabId === worker.tabId) status = d.statusCode; };
  const onError = (d) => { if (d.tabId === worker.tabId && d.error !== "net::ERR_ABORTED") netError = d.error; };
  chrome.webRequest.onCompleted.addListener(onCompleted, { urls: ["<all_urls>"], types: ["main_frame"] });
  chrome.webRequest.onErrorOccurred.addListener(onError, { urls: ["<all_urls>"], types: ["main_frame"] });
  const clicks = [];
  let lastLearned = 0;
  const onLearned = (msg, sender) => {
    if (msg?.cmd === "mg-learned-click" && sender.tab?.id === worker.tabId) {
      clicks.push(msg.step);
      lastLearned = Date.now();
      log(`Learned click ${clicks.length}: ${msg.step.selector} — waiting for the video…`, "learn");
    }
  };
  const LEARN_QUIET = 6000;   // learning ends this long after both the video was found and the last click
  let foundAt = 0;
  const visited = [url];
  try {
    log("Opening the page…");
    // A page that fails to load (no connection) must not leave the previous episode's video behind
    await chrome.runtime.sendMessage({ cmd: "clear", tabId: worker.tabId });
    await navigate(url);
    if (netError) return { failed: `the page could not be opened (${netError})`, offline: true };
    const tab = await chrome.tabs.get(worker.tabId);
    visited.push(tab.url);
    if ([403, 429, 503].includes(status) && await passCheck(log, play)) {
      // the check is passed; the episode page has loaded behind it
    } else if (status >= 400) {
      return { missing: `HTTP ${status}` };
    }
    // A redirect that only adds to the address (…/show-1x1 → …/show-1x1-c01) is the same episode.
    if (!pathOf(tab.url).startsWith(pathOf(url))) return { missing: "the site redirected elsewhere" };

    if (play.learn) {
      chrome.runtime.onMessage.addListener(onLearned);
      await chrome.windows.update(worker.windowId, { focused: true, width: 1100, height: 760 });
      log("Press play in the episode window (skip any ads as you normally would). " +
          "Download Manager learns these clicks and repeats them for the next episodes.", "learn");
    }
    const probed = new Map();   // stream id -> analysis
    const covered = new Set();  // variant playlists already offered by a master playlist
    let best = null;
    const candidates = [];      // every long stream; quality changes in the player add more
    const choose = () => {
      const wanted = Number(cfg.quality);
      const fits = wanted ? candidates
        .map((c) => ({ c, h: pick(c.r.options, cfg.quality)?.height || 0 }))
        .filter((x) => x.h && x.h <= wanted)
        .sort((a, b) => b.h - a.h) : [];
      return { ...(fits[0]?.c || best), clicks };
    };
    let step = 0, stepSince = Date.now(), lastClick = 0;
    let deadline = Date.now() + (play.learn ? 180 : cfg.wait) * 1000;
    // Pre-roll ads being skipped: keep waiting while the page reacts (up to 4 more minutes).
    const latest = deadline + 240000;
    let presses = 0;   // buttons the page's play/skip helpers pressed (shown when nothing plays)
    const onActed = (msg, sender) => {
      if (msg?.cmd === "mg-acted" && sender.tab?.id === worker.tabId) {
        presses++;
        deadline = Math.min(latest, Math.max(deadline, Date.now() + 25000));
      }
    };
    chrome.runtime.onMessage.addListener(onActed);
    try {
    while (Date.now() < deadline && !stopping) {
      if (play.learn) {
        // sent every round: iframes of the player may appear only later
        chrome.tabs.sendMessage(worker.tabId, { cmd: "mg-learn", on: true }).catch(() => {});
      } else if (play.steps && step < play.steps.length) {
        if (Date.now() - lastClick > 1500) {   // give the page time to react between clicks
          log(`Clicking like you did (${step + 1}/${play.steps.length})…`);
          const r = await chrome.tabs.sendMessage(worker.tabId, { cmd: "mg-click", step: play.steps[step] }).catch(() => null);
          if (r?.clicked || Date.now() - stepSince > 15000) {   // done, or that element never showed up
            step++;
            stepSince = lastClick = Date.now();
          }
        }
        chrome.tabs.sendMessage(worker.tabId, { cmd: "mg-autoplay", clicks: false }).catch(() => {});
      } else {
        if (!probed.size) log("Starting the player…");
        // after replayed clicks only muted play(): clicking play buttons again could pause it
        chrome.tabs.sendMessage(worker.tabId, { cmd: "mg-autoplay", selector: play.selector, clicks: !play.steps })
          .catch(() => {});
      }
      const { items = [] } = await chrome.runtime.sendMessage({ cmd: "list", tabId: worker.tabId });
      for (const item of items) {
        if (probed.has(item.id) || covered.has(item.id)) continue;
        probed.set(item.id, {});
        const r = await chrome.runtime.sendMessage({ cmd: "probe", tabId: worker.tabId, id: item.id }).catch((e) => ({ error: String(e) }));
        probed.set(item.id, r);
        for (const v of r.variants || []) if (v !== item.id) covered.add(v);
        // The real episode: long, not live; a master playlist (more qualities) wins ties
        if (!r.error && !r.live && r.duration >= SHORT_CLIP) {
          candidates.push({ id: item.id, r, url: item.url });
          if (!best || r.duration > best.r.duration + 5 || r.options.length > best.r.options.length) best = { id: item.id, r, url: item.url };
        }
      }
      // Replaying: only after every learned click (one may pick the quality in the player).
      const clicksDone = !play.steps || (step >= play.steps.length && Date.now() - lastClick >= 3000);
      if (best && !play.learn && clicksDone) return choose();
      if (best) {
        if (!foundAt) {
          foundAt = Date.now();
          log("Video found. If the player needs another click to play, or you want another quality, pick it in the player now…", "learn");
        }
        if (Date.now() - Math.max(foundAt, lastLearned) >= LEARN_QUIET) return choose();
      }
      report();   // also asks the app whether Stop was pressed
      await sleep(play.learn ? 1000 : 1500);
    }
    } finally {
      chrome.runtime.onMessage.removeListener(onActed);
    }
    const errors = [...probed.values()].map((r) => r.error).filter(Boolean);
    const seen = ` (${presses} button press${presses === 1 ? "" : "es"}, ${probed.size} stream${probed.size === 1 ? "" : "s"})`;
    if (errors.length) return { failed: errors[0] + seen };
    if (probed.size) return { failed: "only short clips (ads) were found" + seen };
    return { failed: (play.learn ? "no video started within 3 minutes" : "the page opened but no video started") + seen, noVideo: true,
             empty: !presses && !probed.size };
  } finally {
    chrome.webRequest.onCompleted.removeListener(onCompleted);
    chrome.webRequest.onErrorOccurred.removeListener(onError);
    try { visited.push((await chrome.tabs.get(worker.tabId)).url); } catch {}
    chrome.runtime.sendMessage({ cmd: "forget", urls: visited }).catch(() => {});
    if (play.learn) {
      chrome.runtime.onMessage.removeListener(onLearned);
      chrome.tabs.sendMessage(worker.tabId, { cmd: "mg-learn", on: false }).catch(() => {});
      chrome.windows.update(worker.windowId, { width: 760, height: 480 }).catch(() => {});
    }
  }
}

// Players sometimes do not start on the first load (ads, slow scripts): one more try. A site that
// had many episodes opened shortly before may not set up its player at all for a while (no
// buttons, no streams): then it is tried again after longer and longer waits.
async function retryNoVideo(r, url, cfg, log, play) {
  if (!r.failed || !r.noVideo || play.learn || (stopping && !refreshing)) return r;
  log("No video yet — reloading the page and trying once more…");
  r = await grab(url, cfg, log, play);
  for (let wait = 30; r.failed && r.empty && wait <= 120 && !(stopping && !refreshing); wait *= 2) {
    log(`The player did not load — trying again in ${wait} seconds…`);
    await sleep(wait * 1000);
    r = await grab(url, cfg, log, play);
  }
  return r;
}

// Without a browser tab: the app analyses the episode page itself (works on sites whose player
// is not behind JavaScript or a bot check). True if the episode was queued.
async function tryDirect(url, cfg, log, title) {
  log("Looking for the video without opening the page…");
  const post = (path, body) => fetch(APP + path, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) }).then((r) => r.json());
  const page = { url, kind: "page", page_url: url, referer: "", user_agent: navigator.userAgent };
  const r = await post("/probe", { ...page, title: "" }).catch(() => null);
  if (!r || r.error || r.live || !r.options?.length || !(r.duration >= SHORT_CLIP)) return false;
  const option = pick(r.options, cfg.quality);
  if (!option) return false;
  const d = await post("/add", {
    ...page, title: title || r.title || "", selector: option.selector || null, audio: !!option.audio,
    impersonate: !!option.impersonate, height: option.height || null, queue: true, dir: cfg.dir || null,
  }).catch(() => null);
  if (!d?.ok) return false;
  const wanted = Number(cfg.quality);
  const note = wanted && option.height > wanted ? ` — ${wanted}p is not offered for this episode` : "";
  log("Queued (without opening the page): " + option.label + note, "ok");
  return true;
}

// --- whole run ---
// Several sites can be given for the same show (cfg.templates): episodes are spread over them
// in turn, so consecutive downloads do not all load the same server, and an episode a site
// does not have (or does not play) is taken from the next site.
const hostOf = (url) => { try { return new URL(url).host; } catch { return ""; } };

async function run(cfg) {
  const templates = (cfg.templates && cfg.templates.length ? cfg.templates : [cfg.template]).filter(Boolean);
  const anySeason = templates.some((t) => /\{season/.test(t));
  const seasons = anySeason ? range(cfg.seasons) : { from: 1, to: 1 };
  const episodes = range(cfg.episodes);
  // Per site: how its player starts (learned clicks, a selector, or learning on first use)
  // and whether the app finds the video without a browser.
  const sites = templates.map((template) => {
    const site = hostOf(fill(template, 1, 1));
    const steps = (cfg.stepsBySite || {})[site] ?? (site === cfg.site ? cfg.steps : null);
    return { template, site, play: cfg.play ? { selector: cfg.play } : steps ? { steps } : { learn: true }, direct: null, dead: false };
  });
  let queued = 0, missing = 0, failed = 0, turn = 0;
  const queuedStreams = new Set();   // the same stream twice means the page did not change
  const summary = () => { summaryText = `${queued} queued · ${failed} failed · ${missing} not found`; report(); };

  // One episode on one site: {ok} | {missing} | {failed, noVideo} | {stop}
  async function onSite(site, url, title, log) {
    if (site.direct !== false) {
      if (await tryDirect(url, cfg, log, title)) {
        site.direct = true;
        return { ok: true };
      }
      if (site.direct === null) site.direct = false;   // this site needs the browser
    }
    await ensureWorker();
    let r = await grab(url, cfg, log, site.play);
    for (let tries = 0; r.offline && !stopping && tries < 20; tries++) {
      log(`Failed: ${r.failed} — trying again in 15 seconds…`);
      await sleep(15000);
      r = await grab(url, cfg, log, site.play);
    }
    if (r.offline) return { stop: r.failed };
    r = await retryNoVideo(r, url, cfg, log, site.play);
    if (site.play.learn && r.failed) {
      site.dead = true;   // its clicks could not be learned: the other sites go on
      return { failed: r.failed + " — nothing learned for " + site.site };
    }
    if (site.play.learn && r.r) {
      learnedReport = { site: site.site, steps: r.clicks };
      site.play = { steps: r.clicks };
    }
    if (r.missing) return { missing: r.missing };
    if (r.failed) return { failed: r.failed, noVideo: r.noVideo };
    if (queuedStreams.has(r.url)) return { failed: "the page shows the same video as an earlier episode", noVideo: true };
    queuedStreams.add(r.url);
    const option = pick(r.r.options, cfg.quality);
    // How to find this episode's stream again: addresses often expire while it waits in the queue.
    const refresh = { page: url, quality: cfg.quality, steps: site.play.steps || null, selector: site.play.selector || null, wait: cfg.wait };
    const d = await chrome.runtime.sendMessage({ cmd: "download", tabId: worker.tabId, id: r.id, option, title, series: true, refresh, dir: cfg.dir || null })
      .catch((err) => ({ ok: false, error: String(err) }));
    if (!d.ok) return { failed: d.error };
    const wanted = Number(cfg.quality);
    const note = wanted && option.height > wanted ? ` — ${wanted}p is not offered for this episode` : "";
    log("Queued: " + option.label + note + (sites.length > 1 ? ` (${site.site})` : ""), "ok");
    return { ok: true };
  }

  for (let s = seasons.from; s <= seasons.to && !stopping; s++) {
    let foundInSeason = false;
    let noVideoInARow = 0;   // open ranges on sites that answer every number with an empty page
    for (let e = episodes.from; e <= episodes.to && !stopping; e++) {
      const label = anySeason ? `S${two(s)}E${two(e)}` : `E${two(e)}`;
      const title = cfg.name ? fill(cfg.name, s, e) : "";
      // Sites in turn, starting with the next one; each is a fallback for the others.
      const order = sites.map((_, i) => sites[(turn + i) % sites.length]).filter((x) => !x.dead);
      turn++;
      if (!order.length) { stopping = true; break; }
      const log = addRow(label, fill(order[0].template, s, e));
      let result = null, missingEverywhere = true, reason = "";
      const reasons = [];   // what each site answered, for the row when none had it
      for (const site of order) {
        if (stopping) break;
        const url = fill(site.template, s, e);
        if (site !== order[0]) log(`Trying ${site.site}…`);
        result = await onSite(site, url, title, log);
        if (result.ok || result.stop) break;
        if (!result.missing) missingEverywhere = false;
        reason = result.missing ? `not found on ${site.site}` : result.failed;
        reasons.push(`${site.site}: ${result.missing ? "not found" : result.failed}`);
      }
      if (result?.stop) {
        log("Failed: " + result.stop + " — stopping", "err");
        failed++;
        summary();
        stopping = true;
        break;
      }
      if (result?.ok) {
        queued++;
        foundInSeason = true;
        noVideoInARow = 0;
        summary();
        await serveRefreshes();
        continue;
      }
      if (missingEverywhere) {
        log(`Not found (${reason})`, "miss");
        missing++;
        summary();
        if (episodes.to === Infinity) break;   // open range: the season ends here
        continue;
      }
      log("Failed: " + (reasons.length > 1 ? reasons.join(" · ") : reason), "err");
      failed++;
      summary();
      noVideoInARow = result?.noVideo ? noVideoInARow + 1 : 0;
      if (episodes.to === Infinity && noVideoInARow >= 2) break;
      foundInSeason ||= !result?.noVideo;
    }
    if (!foundInSeason && seasons.to === Infinity) break;   // open range: no such season
  }
  if (worker) chrome.windows.remove(worker.windowId).catch(() => {});
  worker = null;
  summaryText = `${queued} queued · ${failed} failed · ${missing} not found` + (stopping ? " — stopped" : " — finished");
}

// --- fresh addresses for downloads waiting in the queue ---
// The app lists downloads whose stream address expired (or is old); the episode page is
// opened again the same way and the new address is handed back.
const refreshDone = new Map();   // download id -> time it was last refreshed here

async function serveRefreshes() {
  for (const { id, info } of lastReply.refresh || []) {
    if (Date.now() - (refreshDone.get(id) || 0) < 30000 || !info?.page) continue;
    refreshDone.set(id, Date.now());
    const log = addRow("Refresh", info.page);
    const play = info.steps ? { steps: info.steps } : info.selector ? { selector: info.selector } : {};
    const cfg = { quality: info.quality || "best", wait: Number(info.wait) || 60 };
    let r = { failed: "not tried" };
    try {
      await ensureWorker();
      r = await retryNoVideo(await grab(info.page, cfg, log, play), info.page, cfg, log, play);
    } catch (e) {
      r = { failed: String(e.message || e) };
    }
    const option = r.r && pick(r.r.options, cfg.quality);
    if (option) {
      await chrome.runtime.sendMessage({ cmd: "refreshed", downloadId: id, tabId: worker.tabId, id: r.id, option }).catch(() => {});
      log("New download address found", "ok");
    } else {
      await chrome.runtime.sendMessage({ cmd: "refreshed", downloadId: id, failed: true }).catch(() => {});
      log("Failed: " + (r.failed || r.missing || "no video"), "err");
    }
  }
}

// Stays open while the main queue still has downloads that may need a fresh address.
async function refreshLoop() {
  refreshing = true;
  stopping = false;
  // Stays open a while after the queue is done, so the next series started in the app is
  // taken here: launching Chrome again would bring it to the front.
  let idleSince = Date.now();
  while (Date.now() - idleSince < IDLE_OPEN) {
    await report();
    if ((lastReply.refresh || []).length) {
      await serveRefreshes();
      if (worker) { chrome.windows.remove(worker.windowId).catch(() => {}); worker = null; }
    }
    if (lastReply.keep) idleSince = Date.now();
    const next = await takeJob();
    if (next && !next.refreshOnly) return next;
    document.getElementById("now").textContent = "Waiting for the download queue…";
    await sleep(4000);
  }
  return null;
}

/** The series job the app's window started (null if none). */
async function takeJob() {
  try { return (await (await fetch(APP + "/series/job", { method: "POST" })).json()).job; } catch { return null; }
}

// --- start: take the job from the app ---
const IDLE_OPEN = 10 * 60 * 1000;   // how long the runner waits for another series when idle

(async () => {
  let cfg = null;
  for (let i = 0; i < 10 && !cfg; i++) {
    cfg = await takeJob();
    if (!cfg) await sleep(1000);
  }
  while (cfg) {
    if (!cfg.refreshOnly) {
      rows.length = 0;
      summaryText = "";
      stopping = false;
      refreshing = false;
      try {
        await run(cfg);
      } catch (e) {
        summaryText = "Failed: " + (e.message || e);
      }
      await report({ done: true });
    }
    cfg = await refreshLoop();
  }
  window.close();
})();

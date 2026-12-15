const style = document.createElement("style");
style.textContent = MG_CSS;
document.head.append(style);

document.getElementById("series").onclick = (e) => {
  e.preventDefault();
  chrome.runtime.sendMessage({ cmd: "openSeries" }).catch(() => {});
  window.close();
};

async function initSettings(tab) {
  let site = "";
  try { site = new URL(tab.url).hostname; } catch {}
  const icon = document.getElementById("opt-icon");
  const capture = document.getElementById("opt-capture");
  const here = document.getElementById("opt-site");
  const row = document.getElementById("opt-site-row");
  document.getElementById("opt-site-text").textContent = site ? `Show on ${mgSiteKey(site)}` : "Show on this site";
  const refresh = async () => {
    const s = await mgGetSettings();
    icon.checked = s.videoIcon;
    capture.checked = s.captureDownloads;
    here.checked = !s.hiddenSites.includes(mgSiteKey(site));
    here.disabled = !s.videoIcon || !site;
    row.classList.toggle("off", here.disabled);
  };
  capture.onchange = () => chrome.storage.local.set({ captureDownloads: capture.checked });
  icon.onchange = () => chrome.storage.local.set({ videoIcon: icon.checked }).then(refresh);
  here.onchange = () => mgSetSiteHidden(site, !here.checked).then(refresh);
  refresh();
}

// The video most on screen (a playing one first), in any frame of the tab (mgVideoFacts,
// from panel.js, which the page's content scripts share with this injected function).
async function shownVideo(tabId) {
  const found = await chrome.scripting.executeScript({
    target: { tabId, allFrames: true },
    func: () => {
      if (typeof mgVideoFacts !== "function") return null;   // page opened before the extension
      let best = null;
      for (const v of document.querySelectorAll("video")) {
        const r = v.getBoundingClientRect();
        const area = Math.max(0, Math.min(r.right, innerWidth) - Math.max(r.left, 0)) *
          Math.max(0, Math.min(r.bottom, innerHeight) - Math.max(r.top, 0));
        const score = area * (v.paused ? 1 : 4);
        if (area && (!best || score > best.score)) best = { score, ...mgVideoFacts(v) };
      }
      return best;
    },
  }).catch(() => []);
  return found.map((f) => f.result).filter(Boolean).sort((a, b) => b.score - a.score)[0] || null;
}

(async () => {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  initSettings(tab);
  mgRenderPanel(document.getElementById("list"), tab.id, () => window.close(), mgVideoHint(await shownVideo(tab.id)));
})();

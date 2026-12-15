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

(async () => {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  initSettings(tab);
  mgRenderPanel(document.getElementById("list"), tab.id, () => window.close());
})();

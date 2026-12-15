// Extension settings (chrome.storage.local), shared by the page script and the popup.
const MG_DEFAULTS = { videoIcon: true, hiddenSites: [], captureDownloads: true };

async function mgGetSettings() {
  return chrome.storage.local.get(MG_DEFAULTS);
}

function mgSiteKey(hostname) {
  return String(hostname || "").toLowerCase().replace(/^www\./, "");
}

// The icon is shown when video detection is on and the site has not been switched off.
function mgIconAllowed(settings, site) {
  return !!settings.videoIcon && !(settings.hiddenSites || []).includes(mgSiteKey(site));
}

async function mgSetSiteHidden(site, hidden) {
  const { hiddenSites } = await mgGetSettings();
  const key = mgSiteKey(site);
  const next = hidden ? [...new Set([...hiddenSites, key])] : hiddenSites.filter((s) => s !== key);
  await chrome.storage.local.set({ hiddenSites: next });
}

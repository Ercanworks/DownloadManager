// Runs in the page's own context (world: MAIN). Copies the HLS/DASH manifests the player
// downloads, because some sites hand out manifest URLs that work only once — asking again
// gets HTTP 403. content.js forwards the copies to the extension.
(() => {
  const MANIFEST_URL = /\.(m3u8|mpd)(\?|#|$)/i;
  const MANIFEST_CT = /mpegurl|dash\+xml/i;

  function report(url, text) {
    if (typeof text !== "string" || text.length > 3e6) return;
    if (/^\s*#EXTM3U/.test(text) || /<MPD[\s>]/.test(text.slice(0, 3000))) {
      window.postMessage({ __downloadManager: "manifest", url: String(url), text }, "*");
    }
  }

  const originalFetch = window.fetch;
  // The page gets fetch's own promise back, untouched; the copy is made on a side branch
  // that swallows only its own errors (a failed request stays the page's to handle).
  // The real fetch is started from a promise job, not from this function: requests the page's
  // own policy (CSP) blocks are then reported as the page's errors, not this extension's.
  window.fetch = function (...args) {
    const promise = Promise.resolve().then(originalFetch.bind(this, ...args));
    promise.then((response) => {
      try {
        const ct = response.headers.get("content-type") || "";
        const small = Number(response.headers.get("content-length") || 0) < 3e6;
        // Only read likely manifests; never clone video segments
        if (MANIFEST_CT.test(ct) || MANIFEST_URL.test(response.url) || (/^text\//i.test(ct) && small)) {
          response.clone().text().then((t) => report(response.url, t), () => {});
        }
      } catch {}
    }, () => {});
    return promise;
  };

  const originalOpen = XMLHttpRequest.prototype.open;
  XMLHttpRequest.prototype.open = function (...args) {
    this.addEventListener("load", () => {
      try {
        if (this.responseType === "" || this.responseType === "text") report(this.responseURL, this.responseText);
      } catch {}
    });
    return originalOpen.apply(this, args);
  };

  // Cloudflare's bot check page sets this before its scripts run. It has no video, and its
  // test requests that the page's own policy blocks would be reported as this script's errors
  // (they pass through the wrappers above), so the originals are put back there.
  Object.defineProperty(window, "_cf_chl_opt", {
    configurable: true,
    set(value) {
      window.fetch = originalFetch;
      XMLHttpRequest.prototype.open = originalOpen;
      Object.defineProperty(window, "_cf_chl_opt", { value, writable: true, configurable: true, enumerable: true });
    },
  });
})();

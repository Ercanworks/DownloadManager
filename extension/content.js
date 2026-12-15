// Small download icon shown over video players (runs in every frame). Shown only while
// "Show download icon on videos" is on and the site has not been switched off.
(() => {
  if (window.__downloadManagerButton) return;
  window.__downloadManagerButton = true;

  // Series downloads: start the player so it requests its stream. Muted play works without a
  // user gesture; otherwise click the usual play buttons (or the site's own, given by the user).
  const PLAY_BUTTONS = [".vjs-big-play-button", ".jw-display-icon-display", ".plyr__control--overlaid",
    ".dplayer-mobile-play", ".dplayer-play-icon", ".fp-play", ".art-control-play", "[aria-label='Play']",
    "[title='Play']", ".play-button", ".btn-play"];
  // The user's own clicks are learned on the first episode and replayed on the next ones.
  // A step = which frame (top page or an iframe's address) + a CSS path to the clicked element.
  let learning = false;
  const frameKey = () => (window === top
    ? { top: true, origin: location.origin }
    : { top: false, origin: location.origin, path: location.pathname });
  const frameMatches = (f) => (f.top ? window === top && location.origin === f.origin
    : window !== top && location.origin === f.origin && location.pathname === f.path);

  function cssPath(el) {
    const parts = [];
    for (let node = el; node && node.nodeType === 1 && parts.length < 6; node = node.parentElement) {
      if (node.id && !/\d{3,}/.test(node.id)) {   // ids with long numbers change per page
        parts.unshift("#" + CSS.escape(node.id));
        break;
      }
      let part = node.localName;
      const classes = [...node.classList].filter((c) => !/\d{3,}|active|hover|focus|show|hidden|paused|playing/i.test(c));
      if (classes.length) part += "." + classes.slice(0, 2).map((c) => CSS.escape(c)).join(".");
      const siblings = node.parentElement ? [...node.parentElement.children].filter((c) => c.localName === node.localName) : [];
      if (siblings.filter((c) => c.matches(part)).length > 1) part += `:nth-of-type(${siblings.indexOf(node) + 1})`;
      parts.unshift(part);
      if (document.querySelectorAll(parts.join(" > ")).length === 1) break;
    }
    return parts.join(" > ");
  }

  window.addEventListener("click", (e) => {
    if (!learning || !e.isTrusted || !(e.target instanceof Element)) return;
    let el = e.target.closest("button, [role=button], a") || e.target;
    while (el instanceof SVGElement && el.parentElement) el = el.parentElement;   // icon inside a button
    chrome.runtime.sendMessage({ cmd: "mg-learned-click", step: { frame: frameKey(), selector: cssPath(el) } })
      .catch(() => {});
  }, true);

  // Replays a click the way a mouse does it: some players listen to pointer/mouse down, not click
  function press(el) {
    const r = el.getBoundingClientRect();
    const at = { bubbles: true, cancelable: true, view: window, clientX: r.left + r.width / 2, clientY: r.top + r.height / 2 };
    for (const type of ["pointerdown", "mousedown", "pointerup", "mouseup"]) {
      el.dispatchEvent(new (type.startsWith("pointer") ? PointerEvent : MouseEvent)(type, at));
    }
    el.click();
  }

  // Players and ad overlays of many sites, by what their buttons say (Turkish and English).
  const PLAY_WORDS = /^(play|play video|start video|watch|watch now|oynat|videoyu oynat|izle|hemen izle|başlat|videoyu başlat|oynatmaya başla|devam|devam et|continue)$/i;
  const SKIP_WORDS = /^(skip|skip ad|skip ads|reklamı geç|reklamı atla|reklamı kapat|geç|atla|kapat reklam)$/i;

  // Visible, enabled buttons whose label matches; links to other pages are left alone.
  function labelled(words) {
    const out = [];
    for (const el of document.querySelectorAll("button, [role=button], a, div, span, input[type=button]")) {
      if (el.disabled || el.getAttribute("aria-disabled") === "true") continue;
      const own = (el.getAttribute("aria-label") || el.getAttribute("title") || el.value || "").trim();
      const text = own || (el.children.length <= 2 ? (el.textContent || "").trim() : "");
      const t = text.replace(/\s+/g, " ");
      // Turkish capitals (İZLE, REKLAMI GEÇ) lower-case correctly only with the Turkish rules
      if (!text || text.length > 30 || !(words.test(t) || words.test(t.toLocaleLowerCase("tr")))) continue;
      const link = el.closest("a[href]");
      if (link && !/^(#|javascript:)/i.test(link.getAttribute("href") || "")) continue;
      const r = el.getBoundingClientRect();
      if (r.width < 8 || r.height < 8 || getComputedStyle(el).visibility === "hidden") continue;
      if (out.some((o) => o.contains(el))) continue;   // the button, not also its label inside
      out.push(el);
    }
    return out.slice(0, 3);
  }

  // Unlabelled play buttons named so by their class (bigplay, play-btn, vjs-play-button…).
  const PLAY_CLASS = /^(?:[a-z]+[-_])*(?:big-?)?play(?:[-_]?(?:btn|button|icon|large|overlay))?$/i;
  function playClassed() {
    const out = [];
    for (const el of document.querySelectorAll("button, [role=button], div, span, a")) {
      if (![...el.classList].some((c) => PLAY_CLASS.test(c) && !/pause|list|back|fwd|next|prev/i.test(c))) continue;
      const link = el.closest("a[href]");
      if (link && !/^(#|javascript:)/i.test(link.getAttribute("href") || "")) continue;
      const r = el.getBoundingClientRect();
      if (r.width < 8 || r.height < 8 || getComputedStyle(el).visibility === "hidden") continue;
      if (out.some((o) => o.contains(el) || el.contains(o))) continue;
      out.push(el);
    }
    return out.slice(0, 2);
  }

  chrome.runtime.onMessage.addListener((msg, _sender, reply) => {
    if (msg?.cmd === "mg-learn") {
      learning = !!msg.on;
      return;
    }
    if (msg?.cmd === "mg-click") {
      if (!frameMatches(msg.step.frame)) return;   // other frames stay silent
      const started = Date.now();
      const tryClick = () => {
        let el = null;
        try { el = document.querySelector(msg.step.selector); } catch {}
        if (el && el.getClientRects().length) {
          press(el);
          reply({ clicked: true });
        } else if (Date.now() - started < 2000) {
          setTimeout(tryClick, 250);
        } else {
          reply({ clicked: false });
        }
      };
      tryClick();
      return true;
    }
    if (msg?.cmd !== "mg-autoplay") return;
    const videos = [...document.querySelectorAll("video")];
    // "Skip ad" while the ad plays; buttons that leave the page are never pressed.
    // The runner is told when something was pressed: ads take their time, so it waits longer.
    const acted = () => chrome.runtime.sendMessage({ cmd: "mg-acted" }).catch(() => {});
    if (msg.clicks !== false) {
      const skips = labelled(SKIP_WORDS);
      skips.forEach(press);
      if (skips.length) acted();
    }
    if (videos.some((v) => !v.paused)) return;   // already playing: clicking would pause it
    if (msg.clicks !== false) {
      for (const selector of [msg.selector, ...PLAY_BUTTONS].filter(Boolean)) {
        try {
          document.querySelectorAll(selector).forEach((el) => el.getClientRects().length && el.click());
        } catch {}   // an invalid user selector must not stop the rest
      }
      const plays = [...labelled(PLAY_WORDS), ...playClassed()];
      plays.forEach(press);
      if (plays.length) acted();
    }
    for (const v of videos) {
      v.muted = true;
      v.play().catch(() => {});
    }
  });

  // The app's series window started a run: open the extension's runner instead of this page.
  if (window === top && location.origin === "http://127.0.0.1:47821" && location.pathname === "/series-run") {
    chrome.runtime.sendMessage({ cmd: "openRunner" }).catch(() => {});
  }

  // Alt+click downloads a link with the browser itself (IDM behaviour): tell the background.
  document.addEventListener("click", (e) => {
    if (!e.altKey || !e.isTrusted) return;
    const a = e.target instanceof Element && e.target.closest("a[href]");
    if (a) chrome.runtime.sendMessage({ cmd: "bypass", url: a.href }).catch(() => {});
  }, true);

  // Manifest copies from hook.js (page context) → background
  addEventListener("message", (e) => {
    if (e.source === window && e.data?.__downloadManager === "manifest") {
      chrome.runtime.sendMessage({ cmd: "manifest", url: e.data.url, text: e.data.text, frame: location.href })
        .catch(() => {});
    }
  });

  const MIN_W = 200, MIN_H = 120;
  // The top-level site, also from inside a player iframe on another domain
  const ancestors = location.ancestorOrigins;
  const SITE = ancestors && ancestors.length
    ? new URL(ancestors[ancestors.length - 1]).hostname : location.hostname;
  let enabled = false;
  let warmedPage = "";
  // Lets the background analyse the page's video before the menu is opened.
  document.addEventListener("playing", () => {
    if (!enabled || window !== top || warmedPage === location.href) return;
    warmedPage = location.href;
    chrome.runtime.sendMessage({ cmd: "playing" }).catch(() => {});
  }, true);
  const applySettings = (s) => {
    enabled = mgIconAllowed(s, SITE);
    if (!enabled && fab) { open = false; pop.hidden = true; fab.hidden = true; video = null; }
  };
  mgGetSettings().then(applySettings);
  chrome.storage.onChanged.addListener((_c, area) => { if (area === "local") mgGetSettings().then(applySettings); });

  const FAB_CSS = `
    .mg-fab { position: fixed; width: 34px; height: 34px; padding: 0; display: grid; place-items: center;
              color: #fff; background: rgba(20, 22, 26, .72); border: 1px solid rgba(255, 255, 255, .22);
              border-radius: 50%; cursor: pointer; box-shadow: 0 2px 10px #0007; transition: background .15s; }
    .mg-fab:hover { background: #2f7de1; border-color: #2f7de1; }
    .mg-fab svg { width: 18px; height: 18px; }
    .mg-foot { display: flex; justify-content: flex-end; padding: 6px 12px 8px; border-top: 1px solid #2c2c2c; }
    .mg-link { font: 12px "Segoe UI", sans-serif; color: #8fb6ee; background: none; border: 0; cursor: pointer; padding: 0; }
    .mg-link:hover { text-decoration: underline; }
    .mg-pop { position: fixed; width: 320px; max-height: 420px; overflow-y: auto; box-shadow: 0 6px 22px #000c; }
    [hidden] { display: none !important; }
  `;
  let host, fab, pop, video = null, hideTimer = 0, open = false, lastMove = 0;

  function build() {
    host = document.createElement("div");
    host.style.cssText = "all: initial; position: fixed; top: 0; left: 0; z-index: 2147483647;";
    const shadow = host.attachShadow({ mode: "closed" });
    const style = document.createElement("style");
    style.textContent = MG_CSS + FAB_CSS;
    fab = mgEl("button", "mg-fab");
    fab.title = "Download with Download Manager";
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2.2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
    path.setAttribute("d", "M12 4v11M7 10l5 5 5-5M5 20h14");
    svg.append(path);
    fab.append(svg);
    fab.hidden = true;
    pop = mgEl("div", "mg-pop mg-panel");
    pop.hidden = true;
    shadow.append(style, fab, pop);
    fab.addEventListener("click", toggle);
    document.documentElement.append(host);
  }

  function place() {
    if (!video || !fab || fab.hidden) return;
    const r = video.getBoundingClientRect();
    const top = Math.max(r.top + 8, 4);
    fab.style.top = top + "px";
    fab.style.left = Math.max(r.right - fab.offsetWidth - 8, 4) + "px";
    pop.style.top = top + fab.offsetHeight + 4 + "px";
    pop.style.left = Math.max(Math.min(r.right - 8, innerWidth - 8) - 320, 4) + "px";
  }

  function show(v) {
    if (!enabled) return;
    if (!host) build();
    video = v;
    fab.hidden = false;
    place();
    clearTimeout(hideTimer);
    hideTimer = setTimeout(hide, 3000);
  }

  function hide() {
    if (open || !fab) return;
    fab.hidden = true;
    video = null;
  }

  function close() {
    open = false;
    pop.hidden = true;
    hideTimer = setTimeout(hide, 1500);
  }

  async function toggle(e) {
    e.stopPropagation();
    if (open) return close();
    open = true;
    clearTimeout(hideTimer);
    pop.hidden = false;
    place();
    await mgRenderPanel(pop, null, close, mgVideoHint(mgVideoFacts(video)));   // null → the background uses this tab
    if (!open) return;
    const foot = mgEl("div", "mg-foot");
    const hideHere = mgEl("button", "mg-link", "Don't show on this site");
    hideHere.onclick = () => mgSetSiteHidden(SITE, true);
    foot.append(hideHere);
    pop.append(foot);
  }

  // Players often cover the <video> with their own controls, so match by position, not by target
  document.addEventListener("mousemove", (e) => {
    const now = Date.now();
    if (now - lastMove < 150) return;
    lastMove = now;
    for (const v of document.querySelectorAll("video")) {
      const r = v.getBoundingClientRect();
      if (r.width >= MIN_W && r.height >= MIN_H &&
          e.clientX >= r.left && e.clientX <= r.right && e.clientY >= r.top && e.clientY <= r.bottom) {
        show(v);
        return;
      }
    }
  }, { passive: true, capture: true });

  document.addEventListener("mousedown", (e) => {
    if (open && !e.composedPath().includes(host)) close();
  }, true);
  addEventListener("scroll", place, { passive: true, capture: true });
  addEventListener("resize", place);
})();

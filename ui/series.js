'use strict';
// Series downloads: this window holds the settings and shows the progress; the episode pages are
// opened by the browser extension in Chrome (its runner page takes the job over the bridge).
const { invoke } = window.__TAURI__.core;
const $ = (id) => document.getElementById(id);
const FIELDS = ['template', 'others', 'seasons', 'episodes', 'quality', 'dir', 'name', 'play', 'wait'];
let polling = 0;

const store = {
  get(key, fallback) { try { return JSON.parse(localStorage.getItem(key)) ?? fallback; } catch { return fallback; } },
  set(key, value) { try { localStorage.setItem(key, JSON.stringify(value)); } catch {} },
};

function range(text, what) {
  const m = text.trim().match(/^(\d+)\s*(?:-\s*(\d*))?$/);
  if (!m) throw new Error(`${what}: write 3, 1-10 or 1-`);
}

function fill(template, season, episode) {
  return template.replace(/\{(season|episode)(?::(\d+))?\}/g,
    (_, key, pad) => String(key === 'season' ? season : episode).padStart(Number(pad) || 0, '0'));
}

// --- learned clicks, per site ---
const siteOf = (template) => { try { return new URL(fill(template, 1, 1)).host; } catch { return ''; } };
const savedClicks = (site) => store.get('recipes', {})[site];

function saveClicks(site, steps) {
  const recipes = store.get('recipes', {});
  if (steps) recipes[site] = steps;
  else delete recipes[site];
  store.set('recipes', recipes);
  showRecipe();
}

function showRecipe() {
  const site = siteOf(mgAutoTemplate($('template').value) || $('template').value);
  const steps = site && savedClicks(site);
  const note = $('recipe');
  note.textContent = '';
  if (!site) return;
  if (!steps) {
    note.textContent = `Not learned yet for ${site}: on the first episode press play yourself, Download Manager repeats it for the rest.`;
    return;
  }
  note.textContent = `Learned for ${site}: ${steps.length ? steps.length + ' click(s)' : 'starts by itself'} `;
  const forget = document.createElement('a');
  forget.textContent = 'Forget';
  forget.onclick = (e) => { e.preventDefault(); saveClicks(site, null); };
  note.append(forget);
}

// --- progress ---
function render(state) {
  const body = $('rows');
  const rows = state.rows || [];
  while (body.rows.length > rows.length) body.deleteRow(-1);
  rows.forEach((r, i) => {
    let tr = body.rows[i];
    if (!tr) {
      tr = body.insertRow();
      for (let c = 0; c < 3; c++) tr.insertCell();
      tr.cells[0].className = 'ep';
      tr.cells[2].className = 'url';
      tr.scrollIntoView({ block: 'nearest' });
    }
    tr.cells[0].textContent = r.label;
    tr.cells[1].textContent = r.text;
    tr.cells[1].className = r.cls || '';
    tr.cells[2].textContent = r.url;
  });
  $('summary').textContent = state.summary || '';
}

function finish() {
  clearInterval(polling);
  polling = 0;
  $('start').disabled = false;
  $('stop').disabled = true;
}

async function poll() {
  const state = await invoke('series_state').catch(() => null);
  if (!state || state.idle) return;
  if (state.learned) saveClicks(state.learned.site, state.learned.steps);
  if (!state.taken) {
    $('summary').textContent = 'Opening the episode pages in Chrome…';
    if (state.waited >= 25) {
      await invoke('series_stop');
      $('summary').textContent = 'Chrome did not start the series download. Is the Download Manager extension installed and turned on in Chrome?';
      finish();
    }
    return;
  }
  render(state);
  if (state.done) finish();
}

// --- form ---
const saved = store.get('series', {});
for (const f of FIELDS) if (saved[f] != null) $(f).value = saved[f];
showRecipe();
$('template').addEventListener('input', showRecipe);

$('form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  const cfg = Object.fromEntries(FIELDS.map((f) => [f, $(f).value.trim()]));
  cfg.wait = Math.min(300, Math.max(15, Number(cfg.wait) || 60));
  if (!/\{episode/.test(cfg.template)) {
    // A plain episode URL was pasted: find which numbers are the season and the episode
    const template = mgAutoTemplate(cfg.template);
    if (!template) {
      return alert('Could not tell which number in this URL is the episode.\n' +
        'Write {episode} (and {season}) where the numbers go, e.g. …/show-{season}-sezon-{episode}-bolum');
    }
    const example = fill(template, 1, 2);
    if (!confirm(`Read the URL as:\n\n${template}\n\nFor example season 1, episode 2:\n${example}\n\nStart?`)) {
      $('template').value = template;   // left to adjust by hand
      return;
    }
    cfg.template = template;
    $('template').value = template;
  }
  // Other sites: every line becomes a template the same way.
  const others = [];
  for (const line of cfg.others.split(/\r?\n/).map((l) => l.trim()).filter(Boolean)) {
    const t = /\{episode/.test(line) ? line : mgAutoTemplate(line);
    if (!t) return alert(`Could not tell which number is the episode in:\n${line}`);
    if (!others.includes(t) && t !== cfg.template) others.push(t);
  }
  if (others.length && !confirm(`Episodes will be taken in turn from:\n\n${[cfg.template, ...others].map((t) => fill(t, 1, 2)).join('\n')}\n\n(season 1, episode 2 shown). Start?`)) return;
  try {
    range(cfg.episodes, 'Episodes');
    if (/\{season/.test(cfg.template)) range(cfg.seasons, 'Seasons');
  } catch (e) {
    return alert(e.message);
  }
  store.set('series', cfg);
  const site = siteOf(cfg.template);
  const templates = [cfg.template, ...others];
  const stepsBySite = Object.fromEntries(templates.map(siteOf).filter((h) => savedClicks(h)).map((h) => [h, savedClicks(h)]));
  $('rows').textContent = '';
  $('summary').textContent = '';
  $('start').disabled = true;
  $('stop').disabled = false;
  try {
    await invoke('series_start', { spec: { ...cfg, templates, stepsBySite, site, steps: savedClicks(site) || null } });
  } catch (e) {
    $('summary').textContent = 'Chrome could not be started: ' + e;
    return finish();
  }
  polling = setInterval(poll, 700);
});

$('dir-browse').addEventListener('click', async () => {
  const dir = await invoke('pick_folder', { initial: $('dir').value.trim() || null }).catch(() => null);
  if (dir) $('dir').value = dir;
});

$('stop').addEventListener('click', () => {
  invoke('series_stop');
  $('stop').disabled = true;
});

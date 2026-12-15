'use strict';

applyIcons();

/* ---------- state ---------- */
const items = new Map();
const rows = new Map();
const selected = new Set();
let anchor = null;
let filter = 'all';
let query = '';
let sort = { key: 'added', dir: -1 };
let visible = [];
let settings = null;
let loaded = false;

const FILTERS = {
  all: () => true,
  unfinished: (d) => d.state !== 'completed',
  finished: (d) => d.state === 'completed',
  error: (d) => d.state === 'error',
  queue: (d) => d.later && !d.queue,
};
const matches = (f, d) => (f.startsWith('cat:') ? categoryOf(d) === f.slice(4) || (f === 'cat:other' && categoryOf(d) === 'image')
  : f.startsWith('queue:') ? d.later && d.queue === Number(f.slice(6)) : FILTERS[f](d));

// The main download queue (0) and the queues the user added.
const queues = () => [{ id: 0, name: 'Main download queue' }, ...(settings?.queues || [])];

function renderQueueCats() {
  const box = $('#queue-cats');
  box.innerHTML = '';
  for (const q of settings?.queues || []) {
    const b = document.createElement('button');
    b.className = 'cat';
    b.dataset.filter = `queue:${q.id}`;
    b.innerHTML = '<span class="twisty"></span><i data-icon="queue"></i><span class="qname"></span><span class="count"></span>';
    b.querySelector('.qname').textContent = q.name;
    b.onclick = () => { filter = b.dataset.filter; render(); };
    box.appendChild(b);
  }
  applyIcons(box);
  if (filter.startsWith('queue:') && !box.querySelector(`[data-filter="${filter}"]`)) filter = 'queue';
  scheduleRender();
}

const STATE_ORDER = { downloading: 0, queued: 1, paused: 2, error: 3, completed: 4 };
const SORTERS = {
  name: (a, b) => a.file_name.localeCompare(b.file_name, undefined, { numeric: true, sensitivity: 'base' }),
  size: (a, b) => (a.total ?? -1) - (b.total ?? -1),
  status: (a, b) => STATE_ORDER[a.state] - STATE_ORDER[b.state] || (percentOf(a) ?? 0) - (percentOf(b) ?? 0),
  speed: (a, b) => a.speed - b.speed,
  added: (a, b) => a.created_at - b.created_at || a.id - b.id,
};
const dateFmt = new Intl.DateTimeFormat(undefined, { dateStyle: 'short', timeStyle: 'short' });

/* ---------- rendering ---------- */
let renderQueued = false;
function scheduleRender() {
  if (renderQueued) return;
  renderQueued = true;
  requestAnimationFrame(() => { renderQueued = false; render(); });
}

function createRow(id) {
  const tr = document.createElement('tr');
  tr.dataset.id = id;
  tr.innerHTML =
    '<td><div class="name"><img class="ficon" alt=""><span></span></div></td>' +
    '<td class="num"></td><td class="st"><span></span></td>' +
    '<td class="num"></td><td class="num"></td><td></td><td></td>';
  const c = tr.children;
  tr._c = {
    icon: c[0].querySelector('.ficon'), name: c[0].querySelector('span'), size: c[1],
    st: c[2], stText: c[2].querySelector('span'),
    eta: c[3], rate: c[4], date: c[5], desc: c[6],
  };
  rows.set(id, tr);
  return tr;
}

function updateRow(tr, d) {
  const c = tr._c;
  setFileIcon(c.icon, d);
  setText(c.name, d.file_name);
  tr.title = [d.file_name, d.page && `From: ${d.page}`, d.error].filter(Boolean).join('\n');
  setText(c.size, d.total != null ? fmtBytes(d.total, 2) : d.downloaded ? fmtBytes(d.downloaded, 2) : '');
  setText(c.stText, statusText(d));
  const stCls = `st state-${d.state}`;
  if (c.st.className !== stCls) c.st.className = stCls;
  // While the parts are joined no data comes in: no speed or time left to show.
  const running = d.state === 'downloading' && !d.joining;
  setText(c.eta, running && d.total && d.speed > 0 ? fmtDuration((d.total - d.downloaded) / d.speed) : '');
  setText(c.rate, running && d.speed > 0 ? fmtRate(d.speed) : '');
  setText(c.date, dateFmt.format(new Date((d.completed_at || d.created_at) * 1000)));
  setText(c.desc, d.url);
  tr.classList.toggle('sel', selected.has(d.id));
}

function render() {
  const q = query.trim().toLowerCase();
  const cmp = SORTERS[sort.key];
  visible = [...items.values()]
    .filter((d) => matches(filter, d) && (!q || [d.file_name, d.url, d.page, d.dir].some((t) => t && t.toLowerCase().includes(q))))
    .sort((a, b) => sort.dir * cmp(a, b) || b.id - a.id);

  const tbody = $('#list tbody');
  visible.forEach((d, i) => {
    const tr = rows.get(d.id) || createRow(d.id);
    updateRow(tr, d);
    if (tbody.children[i] !== tr) tbody.insertBefore(tr, tbody.children[i] || null);
  });
  while (tbody.children.length > visible.length) tbody.lastElementChild.remove();
  for (const id of rows.keys()) if (!items.has(id)) rows.delete(id);
  $('#empty').hidden = visible.length > 0;

  const all = [...items.values()];
  document.querySelectorAll('.cat').forEach((b) => {
    const n = all.filter((d) => matches(b.dataset.filter, d)).length;
    setText(b.querySelector('.count'), n ? String(n) : '');
    b.classList.toggle('active', b.dataset.filter === filter);
  });
  document.querySelectorAll('thead th[data-sort]').forEach((th) => {
    th.classList.toggle('sorted', th.dataset.sort === sort.key);
    th.classList.toggle('asc', th.dataset.sort === sort.key && sort.dir > 0);
  });

  const active = all.filter((d) => d.state === 'downloading');
  setText($('#st-active'), active.length ? `${active.length} downloading` : 'Ready');
  const speed = active.reduce((s, d) => s + d.speed, 0);
  setText($('#st-speed'), speed ? fmtRate(speed) : '');
  updateToolbar();
}

const selection = () => [...selected].map((id) => items.get(id)).filter(Boolean);
const canResume = (d) => d.state === 'paused' || d.state === 'error';
const canStop = (d) => d.state === 'downloading' || d.state === 'queued';

function updateToolbar() {
  const sel = selection();
  const all = [...items.values()];
  $('#tb-resume').disabled = !sel.some(canResume);
  $('#tb-stop').disabled = !sel.some(canStop);
  $('#tb-stopall').disabled = !all.some(canStop);
  $('#tb-delete').disabled = sel.length === 0;
  $('#tb-delcompleted').disabled = !all.some((d) => d.state === 'completed');
}

/* ---------- selection ---------- */
function selectOnly(id) {
  selected.clear();
  if (id != null) selected.add(id);
  anchor = id;
}

$('#list tbody').addEventListener('mousedown', (e) => {
  const tr = e.target.closest('tr');
  if (!tr) return;
  const id = Number(tr.dataset.id);
  if (e.button === 2 && selected.has(id)) return;
  if (e.shiftKey && anchor != null) {
    const ids = visible.map((d) => d.id);
    const [a, b] = [ids.indexOf(anchor), ids.indexOf(id)].sort((x, y) => x - y);
    if (!e.ctrlKey) selected.clear();
    if (a >= 0) ids.slice(a, b + 1).forEach((x) => selected.add(x));
  } else if (e.ctrlKey) {
    selected.has(id) ? selected.delete(id) : selected.add(id);
    anchor = id;
  } else {
    selectOnly(id);
  }
  render();
});

$('#table-wrap').addEventListener('mousedown', (e) => {
  if (!e.target.closest('tbody tr') && !e.target.closest('thead')) { selectOnly(null); render(); }
});

$('#list tbody').addEventListener('dblclick', (e) => {
  const tr = e.target.closest('tr');
  const d = tr && items.get(Number(tr.dataset.id));
  if (!d) return;
  if (d.state === 'completed') act.open();
  else call('open_progress', { id: d.id });
});

/* ---------- actions ---------- */
let toastTimer;
window.toast = (msg) => {
  const t = $('#toast');
  t.textContent = msg;
  t.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (t.hidden = true), 3500);
};
const ids = () => [...selected];

async function removeItems(list, title) {
  if (!list.length) return;
  const anyCompleted = list.some((d) => d.state === 'completed');
  const anyPartial = list.some((d) => d.state !== 'completed');
  const res = await confirmBox({
    title,
    text: (list.length === 1 ? `"${list[0].file_name}" will be removed from the list.` : `${list.length} downloads will be removed from the list.`) +
      (anyPartial ? ' Unfinished data will be deleted.' : ''),
    check: anyCompleted ? 'Also move downloaded files to the Recycle Bin' : null,
    ok: 'Delete',
  });
  if (!res) return;
  const removed = list.map((d) => d.id);
  removed.forEach((id) => selected.delete(id));
  call('remove', { ids: removed, deleteFile: res.checked });
}

const act = {
  add: () => openAdd(''),
  resume: () => call('resume', { ids: ids() }),
  stop: () => call('pause', { ids: ids() }),
  stopAll: () => call('pause', { ids: [...items.values()].filter(canStop).map((d) => d.id) }),
  resumeAll: () => call('resume', { ids: [...items.values()].filter(canResume).map((d) => d.id) }),
  restart: async () => {
    const sel = selection().filter((d) => d.state !== 'downloading');
    if (!sel.length) return;
    const ok = await confirmBox({
      title: sel.length === 1 ? 'Restart download' : `Restart ${sel.length} downloads`,
      text: 'Downloaded data will be discarded and the download will start from the beginning.',
      ok: 'Restart',
    });
    if (ok) call('restart', { ids: sel.map((d) => d.id) });
  },
  remove: () => removeItems(selection(), selected.size === 1 ? 'Delete download' : `Delete ${selected.size} downloads`),
  removeCompleted: () => removeItems([...items.values()].filter((d) => d.state === 'completed'), 'Delete completed downloads'),
  open: () => { const d = selection()[0]; if (d) call('open_file', { id: d.id }); },
  folder: () => { const d = selection()[0]; if (d) call('open_folder', { id: d.id }); },
  progress: () => { const d = selection()[0]; if (d) call('open_progress', { id: d.id }); },
  refreshAddress: async () => {
    const d = selection()[0];
    if (!d) return;
    try {
      const how = await invoke('refresh_address', { id: d.id });
      toast(how === 'video' ? 'Looking for the video again in the browser…'
        : how === 'page' ? 'The page opened in your browser. Start the same download there again.'
        : 'Start the same download again in your browser.');
    } catch (e) {
      toast(String(e));
    }
  },
  copyUrl: () => navigator.clipboard.writeText(selection().map((d) => d.url).join('\n')).then(() => toast('Address copied')),
  selectAll: () => { visible.forEach((d) => selected.add(d.id)); render(); },
  options: () => openSettings(),
  startQueue: (queue = 0) => call('start_queue', { queue }),
  stopQueue: (queue = 0) => call('stop_queue', { queue }),
  queueAdd: (queue = 0) => call('set_later', { ids: ids(), later: true, queue }),
  queueRemove: () => call('set_later', { ids: ids(), later: false }),
  series: () => call('open_series'),
  exportList: async (list) => {
    try {
      const n = await invoke('export_list', { ids: list.map((d) => d.id) });
      if (n != null) toast(`${n} ${n === 1 ? 'download' : 'downloads'} exported`);
    } catch (e) { toast(String(e)); }
  },
  importList: async () => {
    try {
      const r = await invoke('import_list');
      if (!r) return;
      const [added, errors] = r;
      toast(`${added} ${added === 1 ? 'download' : 'downloads'} added to the queue` + (errors.length ? `, ${errors.length} skipped` : ''));
    } catch (e) { toast(String(e)); }
  },
  batch: () => openBatch(),
  scheduler: () => openScheduler(),
  limiter: () => openLimiter(),
  about: () => $('#dlg-about').showModal(),
  exit: () => call('exit_app'),
};

$('#tb-add').onclick = act.add;
$('#tb-resume').onclick = act.resume;
$('#tb-stop').onclick = act.stop;
$('#tb-stopall').onclick = act.stopAll;
$('#tb-delete').onclick = act.remove;
$('#tb-delcompleted').onclick = act.removeCompleted;
$('#tb-options').onclick = act.options;
$('#tb-scheduler').onclick = () => act.scheduler();
$('#tb-qstart').onclick = () => act.startQueue(0);
$('#tb-qstop').onclick = () => act.stopQueue(0);
$('#tb-series').onclick = () => act.series();

document.querySelectorAll('.cat').forEach((b) => {
  b.onclick = () => { filter = b.dataset.filter; render(); };
});
document.querySelectorAll('thead th[data-sort]').forEach((th) => {
  th.onclick = () => {
    const key = th.dataset.sort;
    sort = sort.key === key ? { key, dir: -sort.dir } : { key, dir: key === 'name' ? 1 : -1 };
    render();
  };
});
$('#search').addEventListener('input', (e) => { query = e.target.value; render(); });

/* ---------- resizable columns (drag the right edge of a header; widths are remembered) ---------- */
(() => {
  const table = $('#list');
  const cols = [...table.querySelectorAll('col')];
  const ths = [...table.querySelectorAll('thead th')];
  const KEY = 'columnWidths';
  const apply = (w) => {
    cols.forEach((c, i) => (c.style.width = w[i] + 'px'));
    table.style.width = w.reduce((a, b) => a + b, 0) + 'px';
  };
  try {
    const w = JSON.parse(localStorage.getItem(KEY));
    if (Array.isArray(w) && w.length === cols.length) apply(w);
  } catch {}
  ths.forEach((th, i) => {
    const grip = document.createElement('span');
    grip.className = 'col-grip';
    th.append(grip);
    grip.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      const w = ths.map((t) => t.getBoundingClientRect().width);
      const x0 = e.clientX, w0 = w[i];
      const move = (ev) => { w[i] = Math.max(40, Math.round(w0 + ev.clientX - x0)); apply(w); };
      const up = () => {
        document.removeEventListener('mousemove', move);
        document.removeEventListener('mouseup', up);
        // the click that ends a drag must not sort the list
        const swallow = (ev) => ev.stopPropagation();
        window.addEventListener('click', swallow, true);
        setTimeout(() => window.removeEventListener('click', swallow, true), 0);
        try { localStorage.setItem(KEY, JSON.stringify(w)); } catch {}
      };
      document.addEventListener('mousemove', move);
      document.addEventListener('mouseup', up);
    });
  });
})();

/* ---------- menus ---------- */
const menu = $('#menu');
let openRoot = null;
function closeMenu() {
  menu.hidden = true;
  openRoot?.classList.remove('open');
  openRoot = null;
}

function showMenu(entries, x, y) {
  menu.innerHTML = '';
  for (const en of entries) {
    if (!en) continue; // an entry that does not apply to the selection
    if (en === 'sep') {
      if (menu.lastElementChild && menu.lastElementChild.tagName !== 'HR') menu.appendChild(document.createElement('hr'));
      continue;
    }
    const [ic, label, fn, enabled = true, key = ''] = en;
    const b = document.createElement('button');
    b.innerHTML = (ic ? icon(ic) : '<svg></svg>') + label + (key ? `<span class="key">${key}</span>` : '');
    b.disabled = !enabled;
    b.onclick = () => { closeMenu(); fn(); };
    menu.appendChild(b);
  }
  if (menu.lastElementChild?.tagName === 'HR') menu.lastElementChild.remove();
  menu.hidden = false;
  const r = menu.getBoundingClientRect();
  menu.style.left = `${Math.min(x, innerWidth - r.width - 4)}px`;
  menu.style.top = `${Math.min(y, innerHeight - r.height - 4)}px`;
}

function rowMenu() {
  const sel = selection();
  const one = sel.length === 1 ? sel[0] : null;
  return [
    ['open', 'Open', act.open, !!(one && one.state === 'completed'), 'Enter'],
    ['folder', 'Open folder', act.folder, !!one],
    ['window', 'Show progress window', act.progress, !!(one && one.state !== 'completed')],
    'sep',
    ['play', 'Resume', act.resume, sel.some(canResume)],
    ['stop', 'Stop', act.stop, sel.some(canStop)],
    ['restart', 'Restart', act.restart, sel.some((d) => d.state !== 'downloading')],
    one && one.state !== 'completed' && ['restart', 'Refresh download address', act.refreshAddress, one.state !== 'downloading'],
    'sep',
    ...queues().map((q) => sel.some((d) => d.state !== 'completed' && !(d.later && d.queue === q.id)) &&
      ['queue', queues().length > 1 ? `Move to “${q.name}”` : 'Add to queue', () => act.queueAdd(q.id), true]),
    sel.some((d) => d.later) && ['queue', 'Remove from queue', act.queueRemove, true],
    'sep',
    ['copy', sel.length > 1 ? 'Copy addresses' : 'Copy address', act.copyUrl, sel.length > 0],
    ['trash', 'Delete', act.remove, sel.length > 0, 'Del'],
  ];
}

const MENUS = {
  tasks: () => [
    ['add', 'Add new download', act.add, true, 'Ctrl+N'],
    ['batch', 'Add batch download', act.batch],
    ['series', 'Series download', act.series],
    'sep',
    [null, 'Import from file…', act.importList],
    [null, 'Export all…', () => act.exportList([...items.values()]), items.size > 0],
    [null, 'Export selected…', () => act.exportList(selection()), selected.size > 0],
    'sep',
    [null, 'Exit', act.exit],
  ],
  file: () => rowMenu(),
  downloads: () => {
    const all = [...items.values()];
    return [
      ['play', 'Resume all', act.resumeAll, all.some(canResume)],
      ['stopall', 'Stop all', act.stopAll, all.some(canStop)],
      'sep',
      ['trashdone', 'Delete completed', act.removeCompleted, all.some((d) => d.state === 'completed')],
      'sep',
      ...queues().flatMap((q) => {
        const name = queues().length > 1 ? ` “${q.name}”` : ' queue';
        const mine = all.filter((d) => d.later && d.queue === q.id);
        return [
          ['qstart', `Start${name}`, () => act.startQueue(q.id), mine.some((d) => d.state !== 'completed')],
          ['qstop', `Stop${name}`, () => act.stopQueue(q.id), mine.some(canStop)],
        ];
      }),
      ['clock', 'Scheduler', act.scheduler],
      ['speed', settings?.speed_limit_on ? 'Speed limiter (on)' : 'Speed limiter', act.limiter],
      'sep',
      ['settings', 'Options', act.options],
    ];
  },
  view: () => [
    [null, 'Select all', act.selectAll, visible.length > 0, 'Ctrl+A'],
    [null, $('#sidebar').hidden ? 'Show categories' : 'Hide categories', () => { $('#sidebar').hidden = !$('#sidebar').hidden; }],
  ],
  help: () => [[null, 'About Download Manager', act.about]],
};

document.querySelectorAll('.menu-root').forEach((root) => {
  const open = () => {
    closeMenu();
    openRoot = root;
    root.classList.add('open');
    const r = root.getBoundingClientRect();
    showMenu(MENUS[root.dataset.menu](), r.left, r.bottom);
  };
  root.addEventListener('mousedown', (e) => { e.stopPropagation(); openRoot === root ? closeMenu() : open(); });
  root.addEventListener('mouseenter', () => { if (openRoot && openRoot !== root) open(); });
});

document.addEventListener('contextmenu', (e) => {
  const tr = e.target.closest('#list tbody tr');
  if (!tr) return;
  const id = Number(tr.dataset.id);
  if (!selected.has(id)) { selectOnly(id); render(); }
  showMenu(rowMenu(), e.clientX, e.clientY);
});
document.addEventListener('mousedown', (e) => { if (!menu.contains(e.target)) closeMenu(); });
window.addEventListener('blur', closeMenu);

/* ---------- dialogs ---------- */
document.querySelectorAll('dialog [data-close]').forEach((b) => (b.onclick = () => b.closest('dialog').close()));

function showError(el, msg) {
  el.textContent = msg || '';
  el.hidden = !msg;
}

async function browse(input) {
  const dir = await call('pick_folder', { initial: input.value || null });
  if (dir) input.value = dir;
}

async function openAdd(text) {
  $('#add-urls').value = text;
  showError($('#add-error'), '');
  $('#dlg-add').showModal();
  $('#add-urls').select();
}

// One address: IDM's "Download File Info" window; several: straight into the list.
async function submitAdd() {
  const text = $('#add-urls').value;
  // A browser's "Copy as cURL" command: one download with its cookies and headers.
  if (/^\s*curl(\.exe)?\s/.test(text)) {
    try {
      await invoke('new_download', { url: text });
    } catch (e) {
      return showError($('#add-error'), String(e));
    }
    return $('#dlg-add').close();
  }
  const urls = text.split(/\s+/).filter(Boolean);
  if (!urls.length) return showError($('#add-error'), 'Enter an address.');
  if (urls.length === 1) {
    try {
      await invoke('new_download', { url: urls[0] });
    } catch (e) {
      return showError($('#add-error'), String(e));
    }
  } else {
    const errors = await call('add_downloads', { urls, dir: null, start: true });
    if (errors.length) return showError($('#add-error'), errors.join('\n'));
  }
  $('#dlg-add').close();
}
$('#dlg-add form').addEventListener('submit', (e) => { e.preventDefault(); submitAdd(); });

async function openSettings() {
  settings = await call('get_settings');
  $('#set-dir').value = settings.download_dir;
  $('#set-max').value = settings.max_concurrent;
  $('#set-conn').value = settings.connections;
  $('#set-progress').checked = settings.show_progress;
  $('#set-complete').checked = settings.show_complete;
  $('#set-autostart').checked = settings.start_with_windows;
  $('#set-clipboard').checked = settings.clipboard_monitor;
  $('#set-catdirs').checked = settings.category_folders;
  $('#set-rotate').checked = settings.proxy_rotation;
  $('#set-proxy-src').value = settings.proxy_source || '';
  $('#set-proxy-list').value = settings.proxy_list || '';
  $('#set-except').value = (settings.capture_exceptions || []).join(' ');
  $('#set-sitedirs').value = (settings.site_folders || []).map((f) => `${f.site} = ${f.dir}`).join('\n');
  showProxyStatus();
  showError($('#set-error'), '');
  $('#dlg-settings').showModal();
}
$('#set-browse').onclick = () => browse($('#set-dir'));

// A server made a download wait for its IP's request quota: offer IP rotation once.
let proxyAskFor = null;
function askForProxies({ id, wait }) {
  if ($('#dlg-proxy-ask').open || settings.proxy_rotation || settings.proxy_asked) return;
  proxyAskFor = id;
  const name = items.get(id)?.file_name || 'a download';
  const minutes = Math.max(1, Math.round(wait / 60));
  $('#pa-text').textContent = `The server of “${name}” accepts no more requests from your IP address for about ${minutes} min. The download waits and then continues by itself.`;
  $('#pa-src').value = settings.proxy_source || '';
  $('#pa-list').value = settings.proxy_list || '';
  showError($('#pa-error'), '');
  $('#dlg-proxy-ask').showModal();
}
$('#pa-no').onclick = async () => {
  await call('set_settings', { settings: { ...settings, proxy_asked: true } });
  settings = await call('get_settings');
  $('#dlg-proxy-ask').close();
};
$('#dlg-proxy-ask form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const proxy_source = $('#pa-src').value.trim();
  const proxy_list = $('#pa-list').value.trim();
  if (!proxy_source && !proxy_list) return showError($('#pa-error'), 'Enter a proxy list address or at least one proxy.');
  $('#pa-ok').disabled = true;
  try {
    await invoke('set_settings', { settings: { ...settings, proxy_rotation: true, proxy_asked: true, proxy_source, proxy_list } });
    settings = await call('get_settings');
    const count = await invoke('use_proxies_now', { id: proxyAskFor });
    $('#dlg-proxy-ask').close();
    (window.toast || alert)(`IP rotation is on: ${count} ${count === 1 ? 'proxy' : 'proxies'} loaded.`);
  } catch (err) {
    showError($('#pa-error'), String(err));
  } finally {
    $('#pa-ok').disabled = false;
  }
});

async function showProxyStatus() {
  const [count, error] = await invoke('proxy_status').catch(() => [0, null]);
  $('#set-proxy-status').textContent = !settings.proxy_rotation ? 'IP rotation is off.'
    : error ? error : `${count} ${count === 1 ? 'proxy' : 'proxies'} loaded.`;
}
$('#dlg-settings form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const next = {
    ...settings,
    clipboard_monitor: $('#set-clipboard').checked,
    download_dir: $('#set-dir').value.trim(),
    max_concurrent: Number($('#set-max').value) || 1,
    connections: Number($('#set-conn').value) || 1,
    show_progress: $('#set-progress').checked,
    show_complete: $('#set-complete').checked,
    start_with_windows: $('#set-autostart').checked,
    category_folders: $('#set-catdirs').checked,
    proxy_rotation: $('#set-rotate').checked,
    proxy_source: $('#set-proxy-src').value.trim(),
    proxy_list: $('#set-proxy-list').value.trim(),
    capture_exceptions: [...new Set($('#set-except').value.split(/[\s,;]+/).map((s) => s.trim().toLowerCase()).filter(Boolean))],
    site_folders: $('#set-sitedirs').value.split('\n').map((l) => l.split('=')).filter((p) => p.length >= 2)
      .map(([site, ...dir]) => ({ site: site.trim().toLowerCase(), dir: dir.join('=').trim() })).filter((f) => f.site && f.dir),
  };
  if (next.proxy_rotation && !next.proxy_source && !next.proxy_list) {
    return showError($('#set-error'), 'Enter a proxy list address or at least one proxy for IP rotation.');
  }
  try {
    await invoke('set_settings', { settings: next });
  } catch (err) {
    return showError($('#set-error'), String(err));
  }
  settings = await call('get_settings');
  $('#dlg-settings').close();
});

function confirmBox({ title, text, check, ok }) {
  const dlg = $('#dlg-confirm');
  $('#cf-title').textContent = title;
  $('#cf-text').textContent = text;
  $('#cf-check-row').hidden = !check;
  $('#cf-check').checked = false;
  $('#cf-check-text').textContent = check || '';
  $('#cf-ok').textContent = ok;
  dlg.returnValue = '';
  dlg.showModal();
  return new Promise((resolve) => {
    const form = dlg.querySelector('form');
    const onSubmit = (e) => { e.preventDefault(); dlg.close('ok'); };
    form.addEventListener('submit', onSubmit, { once: true });
    dlg.addEventListener('close', () => {
      form.removeEventListener('submit', onSubmit);
      resolve(dlg.returnValue === 'ok' ? { checked: $('#cf-check').checked } : null);
    }, { once: true });
  });
}

/* ---------- batch download ---------- */
function batchUrls() {
  const url = $('#b-url').value.trim();
  const from = $('#b-from').value.trim(), to = $('#b-to').value.trim();
  const width = Math.max(1, Number($('#b-width').value) || 1);
  if (!url.includes('*')) throw new Error('Put an asterisk (*) where the number or letter goes.');
  let values;
  if (/^\d+$/.test(from) && /^\d+$/.test(to)) {
    const [a, b] = [Number(from), Number(to)];
    if (b < a) throw new Error('"To" must not be smaller than "From".');
    if (b - a >= 10000) throw new Error('At most 10000 files at once.');
    values = Array.from({ length: b - a + 1 }, (_, i) => String(a + i).padStart(width, '0'));
  } else if (/^[a-z]$/i.test(from) && /^[a-z]$/i.test(to) && from.charCodeAt(0) <= to.charCodeAt(0)) {
    values = Array.from({ length: to.charCodeAt(0) - from.charCodeAt(0) + 1 }, (_, i) => String.fromCharCode(from.charCodeAt(0) + i));
  } else {
    throw new Error('"From" and "To" must both be numbers or both single letters.');
  }
  return values.map((v) => url.replace('*', v));
}

function batchPreview() {
  try {
    const urls = batchUrls();
    $('#b-preview').textContent = `${urls.length} files: ${urls[0]}${urls.length > 1 ? ' … ' + urls[urls.length - 1] : ''}`;
    showError($('#b-error'), '');
  } catch (e) {
    $('#b-preview').textContent = '';
  }
}
['#b-url', '#b-from', '#b-to', '#b-width'].forEach((s) => $(s).addEventListener('input', batchPreview));

function openBatch() {
  showError($('#b-error'), '');
  batchPreview();
  $('#dlg-batch').showModal();
  $('#b-url').focus();
}

async function submitBatch(start) {
  let urls;
  try {
    urls = batchUrls();
  } catch (e) {
    return showError($('#b-error'), e.message);
  }
  const errors = await call('add_downloads', { urls, dir: null, start });
  if (errors.length) return showError($('#b-error'), errors.slice(0, 5).join('\n'));
  $('#dlg-batch').close();
}
$('#b-later').onclick = () => submitBatch(false);
$('#dlg-batch form').addEventListener('submit', (e) => { e.preventDefault(); submitBatch(true); });

/* ---------- scheduler and speed limiter ---------- */
function dayBoxes() {
  return [...document.querySelectorAll('#sc-days input[value]')];
}
$('#sc-daily').onchange = () => dayBoxes().forEach((b) => (b.checked = $('#sc-daily').checked));
dayBoxes().forEach((b) => (b.onchange = () => { $('#sc-daily').checked = dayBoxes().every((x) => x.checked); }));

// The scheduler edits every queue: the main one (settings.schedule, queue_concurrent) and
// the user's queues (settings.queues). Changes are kept per queue until OK.
let schedQueues = [];
let schedCurrent = 0;

function schedLoad(q) {
  const s = q.schedule;
  $('#sc-name').value = q.name;
  $('#sc-name-row').hidden = q.id === 0;
  $('#sc-del').disabled = q.id === 0;
  $('#sc-start-on').checked = s.start_on;
  $('#sc-start').value = s.start_at;
  $('#sc-stop-on').checked = s.stop_on;
  $('#sc-stop').value = s.stop_at;
  const every = !s.days.length || s.days.length === 7;
  dayBoxes().forEach((b) => (b.checked = every || s.days.includes(Number(b.value))));
  $('#sc-daily').checked = every;
  $('#sc-done').value = s.when_done;
  $('#sc-conc').value = q.concurrent || 1;
}

// Keeps the form's values in the queue being edited; false if they are not valid.
function schedSave() {
  const q = schedQueues[schedCurrent];
  if (!q) return true;
  const days = dayBoxes().filter((b) => b.checked).map((b) => Number(b.value));
  if ($('#sc-start-on').checked && !days.length) { toast('Choose at least one day.'); return false; }
  if (q.id !== 0) q.name = $('#sc-name').value.trim() || q.name;
  q.schedule = {
    start_on: $('#sc-start-on').checked,
    start_at: $('#sc-start').value || '02:00',
    stop_on: $('#sc-stop-on').checked,
    stop_at: $('#sc-stop').value || '07:00',
    days: days.length === 7 ? [] : days,
    when_done: $('#sc-done').value,
  };
  q.concurrent = Math.max(1, Math.min(20, Number($('#sc-conc').value) || 1));
  return true;
}

function schedFill() {
  const sel = $('#sc-queue');
  sel.innerHTML = '';
  schedQueues.forEach((q, i) => sel.add(new Option(q.name, String(i))));
  sel.value = String(schedCurrent);
  schedLoad(schedQueues[schedCurrent]);
}

async function openScheduler(queueId = 0) {
  settings = await call('get_settings');
  schedQueues = [
    { id: 0, name: 'Main download queue', schedule: structuredClone(settings.schedule), concurrent: settings.queue_concurrent || 1 },
    ...structuredClone(settings.queues || []),
  ];
  schedCurrent = Math.max(0, schedQueues.findIndex((q) => q.id === queueId));
  schedFill();
  $('#dlg-scheduler').showModal();
}
$('#sc-queue').onchange = () => {
  if (!schedSave()) { $('#sc-queue').value = String(schedCurrent); return; }
  schedCurrent = Number($('#sc-queue').value);
  schedFill();
};
$('#sc-name').addEventListener('input', () => { $('#sc-queue').selectedOptions[0].text = $('#sc-name').value || ' '; });
$('#sc-new').onclick = () => {
  if (!schedSave()) return;
  const id = Math.max(0, ...schedQueues.map((q) => q.id)) + 1;
  schedQueues.push({ id, name: `Queue ${id}`, concurrent: 1,
    schedule: { start_on: false, start_at: '02:00', stop_on: false, stop_at: '07:00', days: [], when_done: 'none' } });
  schedCurrent = schedQueues.length - 1;
  schedFill();
  $('#sc-name').select();
};
// The queue's downloads go to the main queue (when OK is pressed).
$('#sc-del').onclick = () => {
  if (schedCurrent === 0) return;
  schedQueues.splice(schedCurrent, 1);
  schedCurrent = 0;
  schedFill();
};
$('#sc-now').onclick = () => {
  const q = schedQueues[schedCurrent];
  act.startQueue(q.id);
  $('#dlg-scheduler').close();
};
$('#dlg-scheduler form').addEventListener('submit', async (e) => {
  e.preventDefault();
  if (!schedSave()) return;
  const [main, ...rest] = schedQueues;
  await call('set_settings', { settings: { ...settings, schedule: main.schedule, queue_concurrent: main.concurrent, queues: rest } });
  settings = await call('get_settings');
  renderQueueCats();
  $('#dlg-scheduler').close();
});

async function openLimiter() {
  settings = await call('get_settings');
  $('#lim-on').checked = settings.speed_limit_on;
  $('#lim-kb').value = settings.speed_limit_kb;
  $('#dlg-limit').showModal();
}
$('#dlg-limit form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const kb = Math.max(1, Number($('#lim-kb').value) || 1);
  await call('set_settings', { settings: { ...settings, speed_limit_on: $('#lim-on').checked, speed_limit_kb: kb } });
  settings = await call('get_settings');
  $('#dlg-limit').close();
});

/* ---------- keyboard and clipboard ---------- */
const typing = (e) => e.target.closest('input, textarea') || document.querySelector('dialog[open]');

document.addEventListener('keydown', (e) => {
  if (typing(e)) return;
  if (e.key === 'Delete') { e.preventDefault(); act.remove(); }
  else if (e.key === 'Enter') { e.preventDefault(); act.open(); }
  else if (e.key === 'a' && e.ctrlKey) { e.preventDefault(); act.selectAll(); }
  else if (e.key === 'n' && e.ctrlKey) { e.preventDefault(); act.add(); }
  else if (e.key === 'Escape') { selectOnly(null); closeMenu(); render(); }
});

document.addEventListener('paste', (e) => {
  if (typing(e)) return;
  const text = e.clipboardData.getData('text') || '';
  if (/^\s*curl(\.exe)?\s/.test(text)) { e.preventDefault(); return openAdd(text.trim()); }
  const urls = text.match(/https?:\/\/\S+/g);
  if (urls) { e.preventDefault(); openAdd(urls.join('\n')); }
});

/* ---------- events ---------- */
// IDM behaviour: a download that starts opens its progress window.
function onUpdate(d) {
  const before = items.get(d.id);
  items.set(d.id, d);
  if (!loaded || !settings) return;
  const started = d.state === 'downloading' && (!before || before.state !== 'downloading');
  const finished = d.state === 'completed' && before && before.state !== 'completed';
  // Queue downloads run without windows, like IDM's queue processing.
  if (d.later) return;
  if ((started && settings.show_progress) || (finished && settings.show_complete)) {
    invoke('open_progress', { id: d.id }).catch(() => {});
  }
}

(async () => {
  settings = await call('get_settings');
  await listen('downloads', (e) => {
    for (const d of e.payload) onUpdate(d);
    scheduleRender();
  });
  await listen('settings-changed', async () => { settings = await call('get_settings'); renderQueueCats(); });
  await listen('rate-limited', (e) => askForProxies(e.payload));
  await listen('address-refreshed', (e) => toast(`New address received: ${items.get(e.payload)?.file_name || 'download'} continues.`));
  await listen('removed', (e) => {
    items.delete(e.payload);
    selected.delete(e.payload);
    scheduleRender();
  });
  for (const d of await call('list_downloads')) items.set(d.id, d);
  renderQueueCats();
  loaded = true;
  render();
  if (!(await call('bridge_ok'))) {
    $('#st-bridge').textContent = 'Browser extension cannot connect: port 47821 is used by another program';
    $('#st-bridge').hidden = false;
  }
})();

'use strict';
// Shared by the main window and the download progress windows.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (sel) => document.querySelector(sel);

// Windows 11 (Fluent) style line icons: one colour (the text colour), drawn on a 24 grid.
const FOLDER = 'M3 7.5a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z';
const LIST = 'M9 6.5h11M9 12h11M9 17.5h6M4.5 6.5h.01M4.5 12h.01M4.5 17.5h.01';
const ICONS = {
  add: 'M12 5v14M5 12h14',
  play: 'M8 5.5v13l10.5-6.5z',
  pause: 'M8.5 5.5v13M15.5 5.5v13',
  stop: 'M7.5 5.5h9a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2h-9a2 2 0 0 1-2-2v-9a2 2 0 0 1 2-2z',
  stopall: 'M5.5 9h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-8a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2zM8.5 5.5V5a2 2 0 0 1 2-2H19a2 2 0 0 1 2 2v8.5a2 2 0 0 1-2 2h-.5',
  trash: 'M4 6.5h16M9.5 6.5V4.5h5v2M6.5 6.5l.9 12.2a2 2 0 0 0 2 1.8h5.2a2 2 0 0 0 2-1.8l.9-12.2M10 10.5v6M14 10.5v6',
  trashdone: 'M4 6.5h16M9.5 6.5V4.5h5v2M6.5 6.5l.9 12.2a2 2 0 0 0 2 1.8h5.2a2 2 0 0 0 2-1.8l.9-12.2M9.5 13.5l2 2 3.5-4',
  settings: 'M18.86 10.61L21.12 10.81L21.12 13.19L18.86 13.39L17.83 15.87L19.29 17.61L17.61 19.29L15.87 17.83L13.39 18.86L13.19 21.12L10.81 21.12L10.61 18.86L8.13 17.83L6.39 19.29L4.71 17.61L6.17 15.87L5.14 13.39L2.88 13.19L2.88 10.81L5.14 10.61L6.17 8.13L4.71 6.39L6.39 4.71L8.13 6.17L10.61 5.14L10.81 2.88L13.19 2.88L13.39 5.14L15.87 6.17L17.61 4.71L19.29 6.39L17.83 8.13ZM12 9a3 3 0 1 0 0 6a3 3 0 1 0 0-6z',
  clock: 'M12 3a9 9 0 1 0 0 18a9 9 0 1 0 0-18zM12 7.5V12l3 2',
  queue: LIST,
  qstart: 'M9 6.5h11M9 12h6M4.5 6.5h.01M4.5 12h.01M4.5 17.5h.01M15 15.5v5l4.5-2.5z',
  qstop: 'M9 6.5h11M9 12h6M4.5 6.5h.01M4.5 12h.01M4.5 17.5h.01M15.5 15.5h3.5v3.5h-3.5z',
  series: 'M5 5h14a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2zM10.5 9.5v5l4-2.5z',
  open: 'M14 4h6v6M20 4l-8.5 8.5M18 14v4a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h4',
  folder: FOLDER,
  folderopen: FOLDER + 'M12 10.5v5M9.8 13.3l2.2 2.2 2.2-2.2',
  foldercheck: FOLDER + 'M9 13l2 2 4-4',
  folderx: FOLDER + 'M10 11l4 4M14 11l-4 4',
  restart: 'M19.5 12a7.5 7.5 0 1 1-2.2-5.3M19.5 4v4h-4',
  copy: 'M10 8h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-8a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2zM16 8V6a2 2 0 0 0-2-2H6a2 2 0 0 0-2 2v8a2 2 0 0 0 2 2h2',
  window: 'M5 4h14a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2zM3 8.5h18M7 14h6',
  download: 'M12 4v11M7.5 10.5L12 15l4.5-4.5M5 19.5h14',
  speed: 'M4.2 17.5a8.5 8.5 0 1 1 15.6 0M12 15.5l3.5-4.5',
  batch: 'M9 3h9a2 2 0 0 1 2 2v11a2 2 0 0 1-2 2H9a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2zM4 7v12a2 2 0 0 0 2 2h9',
  exit: 'M10 4H6a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h4M15 8l4 4-4 4M19 12H9',
};

function icon(name) {
  const d = ICONS[name];
  return d ? `<svg class="ic" viewBox="0 0 24 24" aria-hidden="true"><path d="${d}"/></svg>` : '<svg class="ic" viewBox="0 0 24 24"></svg>';
}

function applyIcons(root = document) {
  root.querySelectorAll('[data-icon]').forEach((el) => el.insertAdjacentHTML('afterbegin', icon(el.dataset.icon)));
}

// Always the same number of decimals and at most 3 digits before the point, so a
// changing value keeps (nearly) the same width instead of jumping as it grows.
function fmtBytes(n, digits = 1) {
  if (n == null) return '';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let i = 0;
  while (n >= 1000 && i < units.length - 1) { n /= 1024; i++; }
  return `${n.toFixed(i === 0 ? 0 : digits)} ${units[i]}`;
}

function fmtRate(n, digits = 1) {
  return `${fmtBytes(n, digits)}/sec`;
}

function fmtDuration(s) {
  if (!isFinite(s) || s < 0) return '';
  s = Math.round(s);
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), sec = s % 60;
  if (h > 99) return '> 99 h';
  if (h) return `${h} h ${String(m).padStart(2, '0')} min`;
  if (m) return `${m} min ${String(sec).padStart(2, '0')} sec`;
  return `${sec} sec`;
}

const CATEGORY = {
  video: 'mp4 mkv webm avi mov wmv flv m4v ts mpg mpeg 3gp',
  audio: 'mp3 m4a aac flac wav ogg opus wma',
  archive: 'zip rar 7z tar gz bz2 xz iso cab',
  document: 'pdf doc docx xls xlsx ppt pptx txt rtf odt epub csv',
  program: 'exe msi apk dmg deb rpm bat appx msix',
  image: 'jpg jpeg png gif webp bmp svg tif tiff heic',
};

function extOf(name) {
  const i = name.lastIndexOf('.');
  return i > 0 ? name.slice(i + 1).toLowerCase() : '';
}

function categoryOf(d) {
  const ext = extOf(d.file_name);
  for (const [cat, list] of Object.entries(CATEGORY)) if (list.split(' ').includes(ext)) return cat;
  return d.video ? 'video' : 'other';
}

function percentOf(d) {
  if (d.state === 'completed') return 100;
  return d.total ? (d.downloaded / d.total) * 100 : null;
}

function statusText(d) {
  if (d.awaiting) return 'Waiting for new address';
  if (d.state === 'downloading' && d.joining) return 'Joining parts…';
  switch (d.state) {
    case 'completed': return 'Complete';
    case 'queued': return 'Queued';
    case 'error': return 'Error';
    case 'paused': { const p = percentOf(d); return p == null ? 'Stopped' : `${p.toFixed(2)}% stopped`; }
    default: { const p = percentOf(d); return p == null ? 'Receiving data…' : `${p.toFixed(2)}%`; }
  }
}

function setText(el, text) {
  if (el.textContent !== text) el.textContent = text;
}

// A colour variable as the canvas can use it: light-dark() is resolved by letting an element compute it.
function cssVar(name) {
  const probe = cssVar.probe ??= document.body.appendChild(Object.assign(document.createElement('i'), { hidden: true }));
  probe.style.color = `var(${name})`;
  return getComputedStyle(probe).color;
}

/// IDM-style segment bar: downloaded ranges filled, active connection starts marked.
function drawSegments(canvas, d) {
  const ratio = window.devicePixelRatio || 1;
  const w = canvas.clientWidth, h = canvas.clientHeight;
  if (!w || !h) return;
  if (canvas.width !== Math.round(w * ratio)) canvas.width = Math.round(w * ratio);
  if (canvas.height !== Math.round(h * ratio)) canvas.height = Math.round(h * ratio);
  const ctx = canvas.getContext('2d');
  ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
  ctx.fillStyle = cssVar('--bar-bg');
  ctx.fillRect(0, 0, w, h);
  ctx.fillStyle = d.state === 'completed' ? cssVar('--ok') : d.state === 'error' ? cssVar('--err') : cssVar('--accent');
  if (d.state === 'completed') { ctx.fillRect(0, 0, w, h); return; }
  const total = d.total;
  if (!total) return;
  if (!d.segments.length) { ctx.fillRect(0, 0, (Math.min(d.downloaded, total) / total) * w, h); return; }
  for (const s of d.segments) {
    const x0 = (s.start / total) * w, x1 = (Math.min(s.pos, total) / total) * w;
    ctx.fillRect(x0, 0, Math.max(x1 - x0, 0), h);
  }
  ctx.fillStyle = cssVar('--marker');
  d.segments.forEach((s, i) => {
    if (d.active[i]) ctx.fillRect((Math.min(s.pos, total) / total) * w - 1, 0, 2, h);
  });
}

async function call(cmd, args) {
  try { return await invoke(cmd, args); } catch (e) { (window.toast || alert)(String(e)); throw e; }
}

// No browser context menu or text selection outside inputs.
document.addEventListener('contextmenu', (e) => { if (!e.target.closest('input, textarea')) e.preventDefault(); });

// Windows' own icon for a download: its file type, or the program itself once downloaded.
const fileIcons = new Map();
function fileIconTarget(d) {
  const ext = extOf(d.file_name) || (d.video ? 'mp4' : '');
  if (d.state === 'completed' && ['exe', 'ico', 'lnk'].includes(ext)) return `${d.dir}\${d.file_name}`;
  return ext ? '.' + ext : '.bin';
}
function setFileIcon(img, d, large = false) {
  const key = fileIconTarget(d) + (large ? '|L' : '');
  if (img.dataset.key === key) return;
  img.dataset.key = key;
  const apply = (url) => { if (img.dataset.key === key) img.src = url || ''; };
  if (fileIcons.has(key)) return apply(fileIcons.get(key));
  invoke('file_icon', { target: fileIconTarget(d), large }).then((url) => { fileIcons.set(key, url); apply(url); }, () => {});
}

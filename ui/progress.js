'use strict';

applyIcons();
const win = window.__TAURI__.window.getCurrentWindow();
const { LogicalSize } = window.__TAURI__.window;
const id = Number(new URLSearchParams(location.search).get('id'));
const SIZE = { compact: 324, details: 504, done: 200 };
let d = null;
let details = false;
let view = '';
let settings = null;

function setHeight(h) {
  win.setSize(new LogicalSize(520, h)).catch(() => {});
}

function render() {
  if (!d) return;
  const done = d.state === 'completed';
  if (done && settings && !settings.show_complete) return win.close();
  if ((done ? 'done' : 'progress') !== view) {
    view = done ? 'done' : 'progress';
    $('#view-progress').hidden = done || tab !== 'view-progress';
    $('#view-options').hidden = done || tab !== 'view-options';
    $('.pw-tabs').hidden = done;
    $('#view-done').hidden = !done;
    setHeight(done ? SIZE.done : details ? SIZE.details : SIZE.compact);
  }
  const p = percentOf(d);
  const title = done ? `Download complete: ${d.file_name}` : `${p == null ? '' : Math.floor(p) + '% '}${d.file_name}`;
  if (document.title !== title) {
    document.title = title;
    win.setTitle(title).catch(() => {});
  }
  if (done) {
    setFileIcon($('#c-icon'), d, true);
    setText($('#c-size'), fmtBytes(d.total ?? d.downloaded, 2));
    setText($('#c-url'), d.url);
    setText($('#c-path'), `${d.dir}\\${d.file_name}`);
    return;
  }

  const running = d.state === 'downloading';
  const receiving = running && !d.joining;
  setText($('#tab-title'), `Download status`);
  setText($('#p-url'), d.url);
  const status = {
    downloading: d.joining ? 'Joining parts…' : d.connections ? 'Receiving data…' : 'Connecting…',
    queued: 'Waiting in queue',
    paused: 'Paused',
    error: d.error || 'Error',
  }[d.state];
  setText($('#p-status'), status);
  $('#p-status').classList.toggle('err', d.state === 'error');
  setText($('#p-size'), d.total != null ? fmtBytes(d.total, 2) : 'Unknown');
  setText($('#p-done'), `${fmtBytes(d.downloaded, 2)}${p == null ? '' : ` (${p.toFixed(2)} %)`}`);
  setText($('#p-rate'), receiving && d.speed ? fmtRate(d.speed, 2) : '');
  setText($('#p-eta'), receiving && d.total && d.speed ? fmtDuration((d.total - d.downloaded) / d.speed) : '');
  setText($('#p-resume'), d.total == null && !d.video ? 'Unknown' : d.resumable ? 'Yes' : 'No');
  $('#p-bar i').style.width = `${(p ?? 0).toFixed(1)}%`;
  setText($('#p-pause'), running || d.state === 'queued' ? 'Pause' : 'Resume');

  if (details) {
    drawSegments($('#p-seg'), d);
    const body = $('#p-conns');
    // One row per connection. A video's 10 MB requests are not listed one by one.
    let rows;
    if (d.video) {
      rows = d.lanes.map(([bytes, active], i) => ({ i, bytes, info: active ? 'Receiving data…' : running ? 'Waiting' : 'Stopped' }));
    } else {
      // Working connections first, then unfinished parts, then finished ones.
      const rank = (x) => (x.active ? 0 : x.s.pos < x.s.end ? 1 : 2);
      rows = d.segments.map((s, i) => ({ s, i, active: d.active[i] })).sort((a, b) => rank(a) - rank(b) || a.i - b.i)
        .map(({ s, i, active }) => ({ i, bytes: s.pos - s.start, info: s.pos >= s.end ? 'Complete' : active ? 'Receiving data…' : running ? 'Waiting' : 'Stopped' }));
    }
    const rowsWanted = rows.length;
    while (body.children.length < rowsWanted) {
      const tr = document.createElement('tr');
      tr.innerHTML = '<td class="num"></td><td class="num"></td><td></td>';
      body.appendChild(tr);
    }
    while (body.children.length > rowsWanted) body.lastElementChild.remove();
    rows.forEach(({ i, bytes, info }, n) => {
      const c = body.children[n].children;
      setText(c[0], String(i + 1));
      setText(c[1], fmtBytes(bytes, 2));
      setText(c[2], info);
    });
  }
}

/* ---------- tabs: "Download status" and "Options" (speed limiter, on completion) ---------- */
let tab = 'view-progress';
document.querySelectorAll('.pw-tab').forEach((b) => {
  b.onclick = () => {
    tab = b.dataset.tab;
    document.querySelectorAll('.pw-tab').forEach((x) => x.classList.toggle('active', x === b));
    $('#view-progress').hidden = tab !== 'view-progress';
    $('#view-options').hidden = tab !== 'view-options';
    if (tab === 'view-options' && d) {
      $('#o-limit-on').checked = d.speed_limit_kb > 0;
      $('#o-limit-kb').value = d.speed_limit_kb || 512;
      $('#o-done').value = d.on_done || '';
    }
    setHeight(tab === 'view-progress' && details ? SIZE.details : SIZE.compact);
  };
});
function saveOptions() {
  const kb = Math.max(1, Number($('#o-limit-kb').value) || 1);
  call('set_download_options', { id, speedLimitKb: $('#o-limit-on').checked ? kb : 0, onDone: $('#o-done').value });
}
['#o-limit-on', '#o-limit-kb', '#o-done'].forEach((s) => $(s).addEventListener('change', saveOptions));

// The last choice is remembered for the next downloads' windows.
function showDetails(on) {
  details = on;
  $('#p-detail-box').hidden = !details;
  setText($('#p-details'), details ? '<< Hide details' : 'Show details >>');
}
try { showDetails(localStorage.getItem('progressDetails') === '1'); } catch {}
$('#p-details').onclick = () => {
  showDetails(!details);
  try { localStorage.setItem('progressDetails', details ? '1' : '0'); } catch {}
  setHeight(details ? SIZE.details : SIZE.compact);
  requestAnimationFrame(render);
};
$('#p-pause').onclick = () => {
  if (!d) return;
  const running = d.state === 'downloading' || d.state === 'queued';
  call(running ? 'pause' : 'resume', { ids: [id] });
};
// Cancel stops the download (the partial data stays, it can be resumed later) and closes.
$('#p-cancel').onclick = async () => {
  if (d && (d.state === 'downloading' || d.state === 'queued')) await call('pause', { ids: [id] });
  win.close();
};
$('#c-open').onclick = () => call('open_file', { id }).then(() => win.close());
$('#c-folder').onclick = () => call('open_folder', { id }).then(() => win.close());
$('#c-close').onclick = () => win.close();
document.addEventListener('keydown', (e) => { if (e.key === 'Escape') win.close(); });

(async () => {
  settings = await call('get_settings');
  await listen('downloads', (e) => {
    const next = e.payload.find((x) => x.id === id);
    if (next) { d = next; render(); }
  });
  await listen('removed', (e) => { if (e.payload === id) win.close(); });
  d = (await call('list_downloads')).find((x) => x.id === id) || null;
  if (!d) return win.close();
  render();
})();

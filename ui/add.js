'use strict';

const win = window.__TAURI__.window.getCurrentWindow();
const id = Number(new URLSearchParams(location.search).get('id'));
let settings = null;
let info = null;
let nameEdited = false;

const sep = (p) => (p.endsWith('\\') ? p : p + '\\');
const splitPath = (full) => {
  const i = full.lastIndexOf('\\');
  return i < 0 ? ['', full] : [full.slice(0, i), full.slice(i + 1)];
};

function folderFor(category) {
  if (!settings.category_folders || !category) return settings.download_dir;
  return sep(settings.download_dir) + category;
}

// IDM's notes (duplicate, web page, site exception): one line above the buttons, with
// optional buttons [label, action].
function showNote(text, actions = []) {
  $('#fi-note-text').textContent = text;
  const box = $('#fi-note-actions');
  box.innerHTML = '';
  for (const [label, fn] of actions) {
    const b = document.createElement('button');
    b.textContent = label;
    b.onclick = fn;
    box.appendChild(b);
  }
  $('#fi-note').hidden = false;
  fitHeight();
}

// Grows the window to its content (a note or an error may take one or two lines).
function fitHeight() {
  const rows = [...document.querySelectorAll('.fi-body > :not(.fi-buttons):not([hidden])')];
  const bottom = Math.ceil(rows.pop().getBoundingClientRect().bottom);
  win.setSize(new window.__TAURI__.window.LogicalSize(600, bottom + 10 + 36 + 16)).catch(() => {});
}

function showSize(size, approx) {
  setText($('#fi-size'), size ? `${approx ? '~' : ''}${fmtBytes(size, 2)}` : '');
}

$('#fi-cat').onchange = () => {
  const [, name] = splitPath($('#fi-path').value);
  $('#fi-path').value = sep(folderFor($('#fi-cat').value)) + name;
};
$('#fi-path').addEventListener('input', () => { nameEdited = true; });
$('#fi-browse').onclick = async () => {
  const [dir, name] = splitPath($('#fi-path').value);
  const picked = await call('pick_folder', { initial: dir || null });
  if (picked) $('#fi-path').value = sep(picked) + name;
};

async function confirm(start) {
  const [dir, name] = splitPath($('#fi-path').value.trim());
  if (!name) {
    $('#fi-error').textContent = 'Enter a file name.';
    $('#fi-error').hidden = false;
    return;
  }
  try {
    await invoke('confirm_pending', { id, fileName: name, dir, start, queue: Number($('#fi-queue').value) || 0, checksum: $('#fi-sum').value.trim() || null });
    win.close();
  } catch (e) {
    $('#fi-error').textContent = String(e);
    $('#fi-error').hidden = false;
    fitHeight();
  }
}
$('#fi-start').onclick = () => confirm(true);
$('#fi-later').onclick = () => confirm(false);
// The second cancelled download from a site: offer to leave that site's downloads to the browser.
let asking = false;
$('#fi-cancel').onclick = async () => {
  if (asking) return win.close();
  const site = await invoke('cancel_pending', { id }).catch(() => null);
  if (!site) return win.close();
  asking = true;
  document.querySelectorAll('.fi-buttons button, .fi-buttons select').forEach((b) => { if (b.id !== 'fi-cancel') b.disabled = true; });
  showNote(`You cancelled downloads from ${site} twice. Leave its downloads to the browser from now on?`, [
    ['Yes', () => invoke('add_capture_exception', { site }).finally(() => win.close())],
    ['No', () => win.close()],
  ]);
};
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') $('#fi-cancel').click();
  else if (e.key === 'Enter') { e.preventDefault(); confirm(true); }
});

(async () => {
  settings = await call('get_settings');
  // IDM's queue choice for "Download Later" (only when there is more than one queue).
  const qs = [{ id: 0, name: 'Main download queue' }, ...(settings.queues || [])];
  qs.forEach((q) => $('#fi-queue').add(new Option(q.name, String(q.id))));
  $('#fi-queue').hidden = qs.length < 2;
  try {
    info = await invoke('get_pending', { id });
  } catch {
    return win.close();
  }
  $('#fi-url').value = info.url;
  $('#fi-cat').value = info.category;
  $('#fi-path').value = sep(info.dir) + info.file_name;
  $('#fi-desc').value = info.description;
  showSize(info.size, info.video);
  const dup = info.duplicate;
  if (dup) {
    const resumable = dup.state === 'paused' || dup.state === 'error';
    showNote(dup.state === 'completed' ? `Already downloaded as “${dup.file_name}”.`
      : `Already in the list: “${dup.file_name}”.`,
      resumable ? [['Resume existing', () => invoke('resume_duplicate', { id, existing: dup.id }).finally(() => win.close())]] : []);
  }
  $('#fi-start').focus();
  if (!info.video) {
    $('#fi-sum-row').hidden = false;
    fitHeight();
    // Like IDM: ask the server for the size and the real name while the dialog is open.
    const [size, name, page] = await invoke('inspect_pending', { id }).catch(() => [null, null, false]);
    if (size) showSize(size, false);
    if (page && !/\.(html?|xhtml|shtml|mhtml?|php|aspx?|jsp|cgi)$/i.test($('#fi-path').value)) {
      showNote('The server answers with a web page, not a file. The link may have expired or need a login.');
    }
    if (name && !page && !nameEdited && name !== info.file_name && name !== 'download') {
      const CAT = { archive: 'Compressed', document: 'Documents', audio: 'Music', program: 'Programs', video: 'Video' };
      $('#fi-cat').value = CAT[categoryOf({ file_name: name })] || '';
      // A site's own folder (Options) stays; otherwise the new category's folder.
      const siteDir = info.dir !== folderFor(info.category) ? info.dir : null;
      $('#fi-path').value = sep(siteDir || folderFor($('#fi-cat').value)) + name;
    }
  }
})();

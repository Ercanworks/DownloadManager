'use strict';

// IDM's "Download all links with IDM": the page's links, filtered by type, checked by the user.
const win = window.__TAURI__.window.getCurrentWindow();
const id = Number(new URLSearchParams(location.search).get('id'));
let links = [];
const checked = new Set();

// Name from the address (last path part), else the link text.
function nameOf(l) {
  try {
    const part = decodeURIComponent(new URL(l.url).pathname.split('/').pop() || '');
    if (part) return part;
  } catch {}
  return l.text || l.url;
}

const PAGE_EXT = new Set(['', 'html', 'htm', 'php', 'asp', 'aspx', 'jsp', 'shtml', 'xhtml', 'cgi']);

function visibleLinks() {
  const type = $('#lk-type').value;
  const hidePages = $('#lk-hide-pages').checked;
  const q = $('#lk-search').value.trim().toLowerCase();
  return links.filter((l) => (!type || l.cat === type)
    && !(hidePages && PAGE_EXT.has(l.ext))
    && (!q || l.name.toLowerCase().includes(q) || l.url.toLowerCase().includes(q) || l.text.toLowerCase().includes(q)));
}

function render() {
  const rows = $('#lk-rows');
  rows.innerHTML = '';
  const shown = visibleLinks();
  for (const l of shown) {
    const tr = document.createElement('tr');
    tr.innerHTML = '<td><input type="checkbox"></td><td></td><td></td><td class="url"></td>';
    const box = tr.querySelector('input');
    box.checked = checked.has(l.url);
    box.onchange = () => { box.checked ? checked.add(l.url) : checked.delete(l.url); count(); };
    tr.children[1].textContent = l.name;
    tr.children[1].title = l.text || l.name;
    tr.children[2].textContent = l.ext || 'page';
    tr.children[3].textContent = l.url;
    tr.children[3].title = l.url;
    rows.appendChild(tr);
  }
  $('#lk-all').checked = shown.length > 0 && shown.every((l) => checked.has(l.url));
  count();
}

// Only checked links that are also shown are downloaded.
const chosen = () => visibleLinks().filter((l) => checked.has(l.url)).map((l) => l.url);

function count() {
  const n = chosen().length;
  setText($('#lk-count'), `${n} of ${links.length} links checked`);
  $('#lk-start').disabled = $('#lk-later').disabled = n === 0;
}

$('#lk-all').onchange = () => {
  for (const l of visibleLinks()) $('#lk-all').checked ? checked.add(l.url) : checked.delete(l.url);
  render();
};
['#lk-type', '#lk-hide-pages', '#lk-search'].forEach((s) => $(s).addEventListener('input', render));

async function add(start) {
  try {
    const errors = await invoke('add_links', { id, urls: chosen(), start, queue: Number($('#lk-queue').value) || 0 });
    if (errors.length) {
      $('#lk-error').textContent = errors.slice(0, 5).join('\n');
      $('#lk-error').hidden = false;
      return;
    }
    win.close();
  } catch (e) {
    $('#lk-error').textContent = String(e);
    $('#lk-error').hidden = false;
  }
}
$('#lk-start').onclick = () => add(true);
$('#lk-later').onclick = () => add(false);
$('#lk-cancel').onclick = () => invoke('cancel_links', { id }).finally(() => win.close());
document.addEventListener('keydown', (e) => { if (e.key === 'Escape') $('#lk-cancel').click(); });

(async () => {
  const settings = await call('get_settings');
  const qs = [{ id: 0, name: 'Main download queue' }, ...(settings.queues || [])];
  qs.forEach((q) => $('#lk-queue').add(new Option(q.name, String(q.id))));
  $('#lk-queue').hidden = qs.length < 2;
  let view;
  try {
    view = await invoke('get_links', { id });
  } catch {
    return win.close();
  }
  $('#lk-page').textContent = view.title ? `${view.title} — ${view.page_url}` : view.page_url;
  links = view.links.map((l) => {
    const name = nameOf(l);
    const ext = extOf(name);
    return { ...l, text: l.text || '', name, ext, cat: categoryOf({ file_name: name }) };
  });
  // Like IDM: the files are checked at first, web pages are not.
  for (const l of links) if (!PAGE_EXT.has(l.ext)) checked.add(l.url);
  render();
})();

'use strict';
const ar = (navigator.language || '').startsWith('ar');
const L = ar
  ? { on: 'متصل', off: 'KDM مش شغال', cap: 'يلقط التحميلات من المتصفح', none: 'مالقيناش فيديو أو صوت في الصفحة دي', all: 'كل اللينكات', hint: 'Alt + كليك = تحميل عادي', dl: 'حمّل', stream: 'بث (لسه مش مدعوم)', sent: 'اتبعت', found: 'لقينا' }
  : { on: 'Connected', off: 'KDM is not running', cap: 'Catch browser downloads', none: 'No video or audio found on this page', all: 'All links', hint: 'Alt + click = normal download', dl: 'Download', stream: 'Stream (not supported yet)', sent: 'Sent', found: 'Found' };
document.documentElement.dir = ar ? 'rtl' : 'ltr';
const $ = (s) => document.querySelector(s);
const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const fmt = (b) => !b ? '' : b >= 1e9 ? (b / 1e9).toFixed(1) + ' GB' : (b / 1e6).toFixed(1) + ' MB';
const name = (u) => { try { return decodeURIComponent(new URL(u).pathname.split('/').pop()) || u; } catch (e) { return u; } };

(async () => {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  const s = await chrome.runtime.sendMessage({ t: 'state', tabId: tab ? tab.id : -1 });
  $('#st').classList.toggle('on', s.connected);
  $('#stt').textContent = s.connected ? `${L.on} · v${s.version}` : L.off;
  if (!s.connected) chrome.runtime.sendMessage({ t: 'reconnect' });
  $('#capL').textContent = L.cap;
  $('#cap').checked = s.enabled;
  $('#cap').onchange = (e) => chrome.runtime.sendMessage({ t: 'toggle', enabled: e.target.checked });
  $('#hint').textContent = L.hint;
  $('#all').textContent = L.all;
  $('#all').disabled = !s.connected || !tab;
  $('#all').onclick = async () => { const r = await chrome.runtime.sendMessage({ t: 'allLinks', tabId: tab.id, referrer: tab.url }); $('#all').textContent = `${L.sent} (${r.n})`; };
  const m = s.media || [];
  $('#media').innerHTML = m.length
    ? m.map((x, i) => `<div class="row" style="margin-bottom:6px"><div style="min-width:0"><b>${esc(name(x.url))}</b><small>${x.streaming ? L.stream : esc(x.type) + (x.size ? ' · ' + fmt(x.size) : '')}</small></div><button class="pri" data-i="${i}" ${x.streaming || !s.connected ? 'disabled' : ''}>${L.dl}</button></div>`).join('')
    : `<div class="muted">${L.none}</div>`;
  document.querySelectorAll('[data-i]').forEach((b) => {
    b.onclick = async () => { await chrome.runtime.sendMessage({ t: 'download', url: m[+b.dataset.i].url, referrer: tab.url }); b.textContent = L.sent; b.disabled = true; };
  });
})();

// KDM extension service worker: hands downloads to KDM through the native host, finds media, answers link refreshes.
'use strict';
const HOST = 'one.kermi.kdm';
const FILE_EXT = /\.(zip|rar|7z|tar|gz|xz|bz2|zst|exe|msi|msix|iso|img|apk|dmg|mp4|mkv|avi|mov|webm|m4v|wmv|mp3|m4a|flac|wav|aac|ogg|opus|pdf|docx?|xlsx?|pptx?|epub|torrent)(\?|#|$)/i;
const MEDIA_EXT = /\.(mp4|webm|mkv|m4v|mov|mp3|m4a|aac|ogg|opus|flac|m3u8|mpd)(\?|#|$)/i;

let port = null;
let connected = false;
let version = '';
let captureMin = 1 << 20;
let lastAlt = 0;
let retry = null;
const refresh = new Map(); // download id in KDM -> { name, size, until, warned, tabId }

const store = {
  async get(k, d) { try { const r = await chrome.storage.local.get(k); return r[k] ?? d; } catch (e) { return d; } },
  set(o) { return chrome.storage.local.set(o).catch(() => {}); },
};

function browserName() {
  const b = (navigator.userAgentData && navigator.userAgentData.brands) || [];
  return b.some((x) => /edge/i.test(x.brand)) ? 'Edge' : 'Chrome';
}

function connect() {
  if (port) return;
  try { port = chrome.runtime.connectNative(HOST); } catch (e) { port = null; schedule(); return; }
  port.onMessage.addListener(onHost);
  port.onDisconnect.addListener(() => { port = null; connected = false; badge(); schedule(); });
  port.postMessage({ t: 'ping' });
}
function schedule() { clearTimeout(retry); retry = setTimeout(connect, 10000); }
function send(m) {
  connect();
  try { port.postMessage(m); return true; } catch (e) { return false; }
}
function onHost(m) {
  if (m.t === 'pong') { connected = true; version = m.v || ''; if (m.captureMin != null) captureMin = m.captureMin; badge(); }
  if (m.t === 'refresh') startRefresh(m);
}
async function badge() {
  const on = await store.get('enabled', true);
  chrome.action.setBadgeBackgroundColor({ color: connected && on ? '#7a5cff' : '#8a8f9b' });
  chrome.action.setBadgeText({ text: connected ? (on ? '' : 'off') : '!' });
}

async function cookieHeader(url) {
  try { const c = await chrome.cookies.getAll({ url }); return c.map((x) => `${x.name}=${x.value}`).join('; '); } catch (e) { return ''; }
}
function baseName(p) {
  if (!p) return '';
  try { p = decodeURIComponent(p); } catch (e) {}
  return p.split(/[\\/]/).pop().split('?')[0];
}

/* ---------- capturing browser downloads ---------- */
chrome.downloads.onCreated.addListener(async (item) => {
  const url = item.finalUrl || item.url;
  if (!/^https?:/i.test(url) || item.byExtensionId === chrome.runtime.id) return; // blob:, data: stay in the browser
  if (!(await store.get('enabled', true)) || !connected) return;
  if (Date.now() - lastAlt < 1500) return; // Alt + click = normal browser download
  const hit = matchRefresh(item, url);
  if (!hit && item.totalBytes > 0 && item.totalBytes < captureMin) return;
  try { await chrome.downloads.cancel(item.id); await chrome.downloads.erase({ id: item.id }); } catch (e) {}
  const cookies = await cookieHeader(url);
  if (hit) {
    send({ t: 'replace', id: hit.id, url, cookies, referrer: item.referrer || '', ua: navigator.userAgent });
    refresh.delete(hit.id);
    return;
  }
  send({ t: 'add', url, referrer: item.referrer || '', cookies, ua: navigator.userAgent, filename: baseName(item.filename), browser: browserName() });
});

/* ---------- link refresh: KDM asks for a fresh link to the same file ---------- */
async function startRefresh(m) {
  const page = m.referrer || m.url;
  let tabId = null;
  try { const tab = await chrome.tabs.create({ url: page, active: true }); tabId = tab.id; } catch (e) {}
  refresh.set(m.id, { name: m.filename || '', size: m.size || 0, until: Date.now() + 5 * 60000, warned: false, tabId });
  setTimeout(() => {
    const r = refresh.get(m.id);
    if (r && !r.warned) { r.warned = true; send({ t: 'refreshFailed', id: m.id }); }
  }, 60000);
}
function matchRefresh(item, url) {
  const now = Date.now();
  const name = baseName(item.filename) || baseName(new URL(url).pathname);
  for (const [id, r] of refresh) {
    if (now > r.until) { refresh.delete(id); continue; }
    const sameSize = r.size > 0 && item.totalBytes === r.size;
    const sameName = r.name && name && name.toLowerCase() === r.name.toLowerCase();
    if (sameSize || sameName) return { id, ...r };
  }
  return null;
}

/* ---------- media found on pages ---------- */
async function mediaOf(tabId) {
  try { const r = await chrome.storage.session.get('m' + tabId); return r['m' + tabId] || []; } catch (e) { return []; }
}
async function addMedia(tabId, entry) {
  const list = await mediaOf(tabId);
  if (list.some((x) => x.url === entry.url)) return;
  list.unshift(entry);
  await chrome.storage.session.set({ ['m' + tabId]: list.slice(0, 30) }).catch(() => {});
  chrome.action.setBadgeText({ tabId, text: String(Math.min(list.length, 99)) });
}
chrome.webRequest.onHeadersReceived.addListener((d) => {
  if (d.tabId < 0 || !/^https?:/i.test(d.url)) return;
  const h = Object.fromEntries((d.responseHeaders || []).map((x) => [x.name.toLowerCase(), x.value || '']));
  const ct = (h['content-type'] || '').toLowerCase();
  const streaming = /mpegurl|dash\+xml/.test(ct) || /\.(m3u8|mpd)(\?|#|$)/i.test(d.url);
  if (!streaming && !/^(video|audio)\//.test(ct) && !MEDIA_EXT.test(d.url)) return;
  let size = +(h['content-length'] || 0);
  const cr = /\/(\d+)\s*$/.exec(h['content-range'] || '');
  if (cr) size = +cr[1];
  if (!streaming && size > 0 && size < 300 * 1024) return;
  addMedia(d.tabId, { url: d.url, type: streaming ? 'stream' : ct.split(';')[0] || 'media', size, streaming });
}, { urls: ['<all_urls>'], types: ['media', 'xmlhttprequest', 'other'] }, ['responseHeaders']);
chrome.tabs.onUpdated.addListener((tabId, info) => {
  if (info.status === 'loading' && info.url) chrome.storage.session.remove('m' + tabId).catch(() => {});
});
chrome.tabs.onRemoved.addListener((tabId) => chrome.storage.session.remove('m' + tabId).catch(() => {}));

/* ---------- menus ---------- */
chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({ id: 'kdm-link', title: chrome.i18n.getMessage('menuLink'), contexts: ['link'] });
    chrome.contextMenus.create({ id: 'kdm-media', title: chrome.i18n.getMessage('menuMedia'), contexts: ['video', 'audio', 'image'] });
    chrome.contextMenus.create({ id: 'kdm-all', title: chrome.i18n.getMessage('menuAll'), contexts: ['page'] });
  });
});
async function addUrl(url, referrer) {
  if (!url) return;
  if (url.startsWith('magnet:?')) return send({ t: 'add', url });
  if (!/^https?:/i.test(url)) return;
  send({ t: 'add', url, referrer: referrer || '', cookies: await cookieHeader(url), ua: navigator.userAgent, browser: browserName() });
}
async function allLinks(tabId, referrer) {
  try {
    const [r] = await chrome.scripting.executeScript({ target: { tabId }, func: () => [...document.links].map((a) => a.href) });
    const urls = [...new Set((r && r.result) || [])].filter((u) => u.startsWith('magnet:?') || (/^https?:/i.test(u) && FILE_EXT.test(u)));
    if (urls.length) send({ t: 'links', urls, referrer, ua: navigator.userAgent, browser: browserName() });
    return urls.length;
  } catch (e) { return 0; }
}
chrome.contextMenus.onClicked.addListener((info, tab) => {
  if (info.menuItemId === 'kdm-link') addUrl(info.linkUrl, info.pageUrl);
  if (info.menuItemId === 'kdm-media') addUrl(info.srcUrl, info.pageUrl);
  if (info.menuItemId === 'kdm-all' && tab) allLinks(tab.id, info.pageUrl);
});

/* ---------- messages from content script and popup ---------- */
chrome.runtime.onMessage.addListener((m, sender, reply) => {
  (async () => {
    if (m.t === 'alt') lastAlt = Date.now();
    if (m.t === 'state') reply({ connected, version, enabled: await store.get('enabled', true), media: await mediaOf(m.tabId) });
    if (m.t === 'toggle') { await store.set({ enabled: m.enabled }); badge(); reply({ ok: true }); }
    if (m.t === 'download') { await addUrl(m.url, m.referrer); reply({ ok: connected }); }
    if (m.t === 'allLinks') reply({ n: await allLinks(m.tabId, m.referrer) });
    if (m.t === 'bestMedia') { const list = (await mediaOf(sender.tab.id)).filter((x) => !x.streaming); reply({ url: list.length ? list.sort((a, b) => b.size - a.size)[0].url : null }); }
    if (m.t === 'reconnect') { connect(); reply({ ok: true }); }
  })();
  return true;
});

connect();
badge();

// KDM content script: Alt + click keeps a download in the browser; a small "Download with KDM" button over videos.
(() => {
  'use strict';
  if (window.__kdm) return;
  window.__kdm = true;
  const ar = (navigator.language || '').startsWith('ar');
  document.addEventListener('mousedown', (e) => { if (e.altKey) chrome.runtime.sendMessage({ t: 'alt' }).catch(() => {}); }, true);

  let btn = null;
  let target = null;
  function button() {
    if (btn) return btn;
    btn = document.createElement('button');
    btn.type = 'button';
    btn.textContent = ar ? '⬇ حمّل بـ KDM' : '⬇ Download with KDM';
    Object.assign(btn.style, {
      position: 'fixed', zIndex: 2147483647, padding: '5px 10px', borderRadius: '8px', border: '0',
      background: '#7a5cff', color: '#fff', font: '600 12px system-ui, sans-serif', cursor: 'pointer',
      boxShadow: '0 6px 18px rgba(0,0,0,.35)', display: 'none',
    });
    btn.addEventListener('click', async (e) => {
      e.preventDefault(); e.stopPropagation();
      let url = target && (target.currentSrc || target.src);
      if (!url || !/^https?:/i.test(url)) {
        const r = await chrome.runtime.sendMessage({ t: 'bestMedia' }).catch(() => null);
        url = r && r.url;
      }
      if (url) chrome.runtime.sendMessage({ t: 'download', url, referrer: location.href }).catch(() => {});
      btn.textContent = url ? (ar ? '✓ اتبعت لـ KDM' : '✓ Sent to KDM') : (ar ? 'البث ده مش مدعوم لسه' : 'This stream is not supported yet');
      setTimeout(() => { btn.textContent = ar ? '⬇ حمّل بـ KDM' : '⬇ Download with KDM'; }, 2500);
    });
    document.documentElement.appendChild(btn);
    return btn;
  }
  function place(v) {
    const r = v.getBoundingClientRect();
    if (r.width < 200 || r.height < 120) return hide();
    const b = button();
    b.style.display = 'block';
    b.style.top = Math.max(4, r.top + 10) + 'px';
    b.style.left = Math.max(4, r.right - b.offsetWidth - 10) + 'px';
  }
  function hide() { if (btn) btn.style.display = 'none'; }
  document.addEventListener('mouseover', (e) => {
    const v = e.target.closest && e.target.closest('video');
    if (v) { target = v; place(v); } else if (e.target !== btn) { hide(); }
  }, true);
  window.addEventListener('scroll', () => { if (target && btn && btn.style.display === 'block') place(target); }, { passive: true });
})();

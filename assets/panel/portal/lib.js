// Helpers every tab uses. Anything Frank sent is text: pass it through esc before it goes into HTML.
let projects = [];

// The project list from GET /api/projects, for pn.
export const setProjects = (list) => { projects = list; };

export const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);

// "a moment ago", "12 min ago", "3 h ago"; ms is an epoch time.
export function ago(ms) {
  const m = Math.max(0, Math.round((Date.now() - ms) / 60000));
  return m < 1 ? 'a moment ago' : m < 60 ? `${m} min ago` : `${Math.round(m / 60)} h ago`;
}

// The time of day for an epoch time; from before today, the date comes first.
export function clock(ms) {
  const time = new Date(ms).toLocaleTimeString('en-NZ', { hour: 'numeric', minute: '2-digit' });
  const today = new Date();
  today.setHours(0, 0, 0, 0);
  if (ms >= today.getTime()) return time;
  return `${new Date(ms).toLocaleDateString('en-NZ', { day: 'numeric', month: 'short' })} ${time}`;
}

// A dollar amount: cents under $10, whole dollars above.
export const money = (n) => `$${n < 10 ? n.toFixed(2) : Math.round(n).toLocaleString('en-NZ')}`;

// "1 reply", "3 replies"; the caller gives the plural when it is not one word and an s.
// Given only a number, it is shortened: 217000 is "217k".
export function count(n, one, many = `${one}s`) {
  if (one === undefined) return n >= 1000 ? `${Math.round(n / 1000)}k` : String(n);
  return `${n} ${n === 1 ? one : many}`;
}

// A section heading. title and meta are HTML the caller has already escaped; right is HTML too.
export const head = (title, meta = '', right = '') =>
  `<h2 class="sec"><span class="sec-t">${title}</span>${meta ? `<span class="sec-m">${meta}</span>` : ''}<span class="rule"></span>${right}</h2>`;

const luminance = (hex) => {
  const [r, g, b] = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255)
    .map((c) => (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
};

// On the light background a project colour is darkened until its text is readable.
const readable = (hex, bg) => {
  let rgb = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16));
  const text = () => '#' + rgb.map((v) => Math.round(v).toString(16).padStart(2, '0')).join('');
  while ((luminance(bg) + 0.05) / (luminance(text()) + 0.05) < 4.5) rgb = rgb.map((v) => v * 0.93);
  return text();
};

// A project's colour as the page shows it in the current theme.
export function colour(p) {
  if (!p?.colour) return 'var(--accent)';
  return document.documentElement.dataset.theme === 'light' || document.documentElement.dataset.bg === 'light' ? readable(p.colour, '#f4f0e6') : p.colour;
}

// A project's name in its colour, linked to its page (link false: no link). key is a project key; no project gives Main.
export function pn(key, link = true) {
  const project = projects.find((x) => x.key === key);
  if (!project) return '<span class="pn" style="--p:var(--accent)">Main</span>';
  const style = `--p:${esc(colour(project))}`;
  return link ? `<a class="pn" style="${style}" href="#project/${encodeURIComponent(project.key)}">${esc(project.name)}</a>`
    : `<span class="pn" style="${style}">${esc(project.name)}</span>`;
}

// An agent's states: sign and word, as the contract names them.
const STATE = {
  working: ['◆', 'working'], waiting: ['◐', 'waiting'], stuck: ['‖', 'stuck'], done: ['✓', 'done'],
  failed: ['✗', 'failed'], stopped: ['·', 'stopped'],
};

// The mark for an agent's state: sign and word.
export const stateMark = (s) => `<span class="st st-${esc(s)}"><span aria-hidden="true">${STATE[s]?.[0] ?? '·'}</span> ${esc(STATE[s]?.[1] ?? s)}</span>`;

let toastTimer;
let toastAllowed = null;
// Sets a test every toast must pass to be shown; app.js keeps a lost-connection toast back until the loss lasts.
export const filterToast = (fn) => { toastAllowed = fn; };
// A short message at the foot of the page.
export function toast(text) {
  if (!text || (toastAllowed && !toastAllowed(text))) return;
  const el = document.getElementById('toast');
  el.textContent = text;
  el.classList.add('show');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.remove('show'), 2400);
}

// Opens the overlay with a dialog holding html; wide makes it the picture size.
export function openSheet(html, label, wide = false) {
  const overlay = document.getElementById('overlay');
  overlay.innerHTML = `<div class="sheet${wide ? ' wide' : ''}" role="dialog" aria-modal="true" aria-label="${esc(label)}">${html}</div>`;
  overlay.hidden = false;
}

export function closeOverlay() {
  const overlay = document.getElementById('overlay');
  overlay.hidden = true;
  overlay.innerHTML = '';
}

// A picture in the overlay, with its close button focused.
export function showImage(src, title) {
  openSheet(`<div class="shot-h"><span class="v">${esc(title)}</span><button class="btn" data-act="close">Close</button></div><img class="big-shot" src="${esc(src)}" alt="${esc(title)}">`, title, true);
  document.querySelector('#overlay [data-act=close]').focus();
}

// Copies text to the clipboard; the toast says what was copied, or shows the text when copying is refused.
export function copy(text) {
  navigator.clipboard?.writeText(text).then(() => toast('Copied: ' + text), () => toast(text));
}

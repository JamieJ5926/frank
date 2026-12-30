// The search box: type a few letters, get to a project, post, agent, piece of research, runbook or setting.
// The box, its rows and its keys are the mock-up's (app.js: palette, results).
import { esc, openSheet, closeOverlay } from './lib.js';

const PAUSE_MS = 150; // he has stopped typing
let box = null; // the open box and what it shows

export default {
  name: 'search',
  act: {
    'search-pick': (el) => pick(Number(el.dataset.i)),
  },
};

export function open(ctx) {
  if (box) {
    box.input.focus();
    box.input.select();
    return;
  }
  const back = document.activeElement;
  openSheet('<input id="q" placeholder="Open a project, question, chat, post or agent" autocomplete="off" aria-label="Open anything" role="combobox" aria-expanded="true" aria-controls="results"><ul id="results" role="listbox"></ul>', 'Open anything');
  const input = document.getElementById('q');
  const list = document.getElementById('results');
  box = { ctx, input, list, back, hits: [], at: 0, seq: 0, timer: 0, asked: null, shown: null, go: false, picked: false };
  input.addEventListener('input', () => {
    clearTimeout(box.timer);
    box.go = false;
    box.timer = setTimeout(ask, PAUSE_MS);
  });
  input.addEventListener('keydown', onKey);
  // Escape, a tap outside and a change of page all take the box away: see it go, however it went
  const watch = new MutationObserver(() => {
    if (input.isConnected) return;
    watch.disconnect();
    clearTimeout(box.timer);
    const { back: was, picked } = box;
    box = null;
    if (!picked && was?.isConnected) was.focus({ preventScroll: true });
  });
  watch.observe(document.getElementById('overlay'), { childList: true });
  input.focus();
  ask();
}

// Asks for what is in the box. Only the answer to the newest question is drawn.
async function ask() {
  const mine = box;
  const q = mine.input.value;
  const seq = ++mine.seq;
  mine.asked = q;
  let answer;
  try {
    answer = await mine.ctx.get('search', { q });
  } catch (e) {
    if (box !== mine || seq !== mine.seq) return;
    mine.hits = [];
    mine.asked = null;
    mine.go = false;
    mine.list.innerHTML = `<li class="sub none">${esc(e.message)}</li>`;
    return;
  }
  if (box !== mine || seq !== mine.seq) return;
  mine.shown = q;
  draw(answer);
  if (mine.go) pick(0);
}

function draw({ groups, searched, missed }) {
  box.hits = [];
  box.at = 0;
  let html = '';
  for (const { kind, hits, more } of groups) {
    for (const hit of hits) {
      const i = box.hits.push(hit) - 1;
      html += `<li role="option" id="hit-${i}" aria-selected="${i === 0}"><button data-act="search-pick" data-i="${i}">
        <span class="kind">${esc(kind.toLowerCase())}</span><span class="r-t">${esc(hit.title)}</span><span class="sub">${esc(hit.sub) || '&nbsp;'}</span></button></li>`;
    }
    if (more) html += `<li role="presentation" class="sub none">${more} more. Type another word.</li>`;
  }
  if (!box.hits.length) html = `<li class="sub none">Nothing matches. Searched ${esc(searched.join(', '))}.</li>`;
  if (missed.length) html += `<li role="presentation" class="sub none">Could not search ${esc(missed.join(', '))} this time.</li>`;
  box.list.innerHTML = html;
  box.list.scrollIntoView({ block: 'nearest' });
  mark();
}

// Shows which row Enter opens.
function mark() {
  for (const [i, row] of [...box.list.querySelectorAll('[role=option]')].entries()) row.setAttribute('aria-selected', String(i === box.at));
  const row = document.getElementById(`hit-${box.at}`);
  if (row) box.input.setAttribute('aria-activedescendant', row.id);
  else box.input.removeAttribute('aria-activedescendant');
  row?.scrollIntoView({ block: 'nearest' });
}

function onKey(e) {
  if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault();
    const n = box.hits.length;
    if (!n) return;
    box.at = (box.at + (e.key === 'ArrowDown' ? 1 : -1) + n) % n;
    mark();
  } else if (e.key === 'Enter') {
    e.preventDefault();
    if (box.shown === box.input.value) {
      pick(box.at);
      return;
    }
    // Enter came before the answer: open the best hit of what he typed when it arrives
    box.go = true;
    clearTimeout(box.timer);
    if (box.asked !== box.input.value) ask();
  } else if (e.key === 'Escape') {
    e.preventDefault();
    e.stopPropagation(); // the frame would blur the box it gives the focus back to
    closeOverlay();
  }
}

function pick(i) {
  const hit = box?.hits[i];
  if (!hit) return;
  const { ctx } = box;
  box.picked = true;
  closeOverlay();
  if (!hit.link.startsWith('#')) {
    window.open(hit.link, '_blank', 'noopener');
    return;
  }
  const there = location.hash === hit.link;
  ctx.go(hit.link);
  const call = new URLSearchParams(hit.link.split('?')[1]).get('call');
  if (!call) return;
  // the card is looked for once the frame has drawn the new page; on that page already, now
  if (there) reveal(call, hit.link);
  else addEventListener('hashchange', () => reveal(call, hit.link), { once: true });
}

// A question is a card on Home: once it is drawn, mark it and bring it into sight.
function reveal(id, hash) {
  const view = document.getElementById('view');
  const find = () => view.querySelector(`[data-row="${CSS.escape(id)}"]`);
  const show = () => {
    const card = find();
    if (!card) return false;
    card.click();
    find()?.scrollIntoView({ block: 'center' });
    return true;
  };
  if (show()) return;
  // Home's first data may still be on its way
  const watch = new MutationObserver(() => {
    if (location.hash !== hash || show()) watch.disconnect();
  });
  watch.observe(view, { childList: true, subtree: true });
}

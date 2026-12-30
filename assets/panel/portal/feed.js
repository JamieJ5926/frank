// Home's feed: one lasting list over every project, newest first, from GET /api/posts without a project. What he is
// reading stays where it is: newer posts wait behind the `new` button, older ones are added at the foot.
// A row is the Posts tab's row (posts.js).
import { ago, count, esc, head } from './lib.js';
import { post } from './posts.js';
import { votes } from './votes.js';

const AHEAD = 600; // older posts are asked for this far above the foot, in px
// the kinds with arrows of their own (votes.js); a landed or install post has none, and any other kind gets done's
const HAS_ARROWS = ['try', 'done', 'problem', 'research', 'mockup', 'note', 'landed', 'install'];

let items = []; // the posts on the page
let next = null; // the cursor for the ones before the last shown
let waiting = 0; // how many are newer than the first shown
let loaded = false;
let loading = false;
let failed = '';

export const fresh = () => waiting;

// The last visit's signatures stay fixed while this visit's live snapshot follows Home.
const VISIT_KEY = 'frankPortalVisit';
const VISIT_GAP = 10 * 60000;
const VISIT_ROWS = 8;
const DAY = 24 * 60 * 60000;
let visitCalls = [];
let visitAnswers = [];
let visitNew = [];
let visitCtx = null;
let visit = (() => {
  try {
    const saved = JSON.parse(localStorage.getItem(VISIT_KEY));
    const object = (value) => value !== null && typeof value === 'object' && !Array.isArray(value);
    const snapshot = (value) => object(value) && Object.values(value).every((sig) => typeof sig === 'string');
    if (!object(saved) || !snapshot(saved.live) || (saved.seen !== null && !snapshot(saved.seen))) return null;
    if (![saved.last, saved.ended, saved.left].every((ms) => Number.isFinite(ms) && ms >= 0)) return null;
    return saved;
  } catch {
    return null;
  }
})();
const keepVisit = () => {
  try {
    localStorage.setItem(VISIT_KEY, JSON.stringify(visit));
  } catch {
    // storage is off
  }
};

export const visitSince = () => {
  if (!visit) return Date.now();
  if (visit.left && Date.now() - visit.left >= VISIT_GAP) return visit.left;
  return visit.seen ? (visit.ended || visit.left || Date.now()) : Date.now();
};

export const noteHome = (home) => {
  visitCalls = Array.isArray(home?.calls) ? home.calls : [];
  visitAnswers = Array.isArray(home?.answers) ? home.answers : [];
};

const keyOf = (item) => `${item.kind === 'call' || item.kind === 'chose' ? 'call' : 'post'}:${item.id}`;
const hasCallAnswer = (call) => call.state === 'answered' || !!call.answer || !!call.reply;
const entries = () => {
  const all = new Map([...visitNew, ...items].map((item) => [keyOf(item), item]));
  for (const call of visitCalls) {
    const key = `call:${call.id}`;
    if (all.has(key)) continue;
    const kind = call.problem ? 'problem' : hasCallAnswer(call) ? 'chose' : 'call';
    all.set(key, { ...call, kind });
  }
  for (const answer of visitAnswers) {
    const key = `call:${answer.id}`;
    if (all.has(key)) continue;
    all.set(key, { ...answer, kind: 'chose' });
  }
  return all;
};
const sigOf = (e) => JSON.stringify([
  e.kind ?? '', e.at ?? 0, e.takenUp ?? false, e.answer ?? '', e.sentAt ?? 0, e.to ?? '',
  e.reply ?? '', e.problem ?? '', e.state ?? '', e.replies ?? 0,
  Array.isArray(e.changes) ? e.changes.map((c) => [c?.group ?? '', c?.text ?? '', c?.installed ?? false]) : [],
]);
const sigs = (all) => Object.fromEntries(Array.from(all, ([key, item]) => [key, sigOf(item)]));

const resumeVisit = (all) => {
  const now = Date.now();
  if (!visit) {
    visit = { seen: null, live: sigs(all), last: now, ended: 0, left: 0 };
    keepVisit();
    return false;
  }
  if (visit.left) {
    if (now - visit.left >= VISIT_GAP) {
      visit = { seen: visit.live, live: sigs(all), last: now, ended: visit.left, left: 0 };
      keepVisit();
      return true;
    }
    visit.left = 0;
  }
  visit.last = now;
  visit.live = sigs(all);
  keepVisit();
  return false;
};

// A refresh in a hidden tab must not move the time he last saw the feed.
const leave = () => {
  if (!visitCtx) return;
  const now = Date.now();
  const live = sigs(entries());
  if (!visit) visit = { seen: null, live, last: now, ended: 0, left: now };
  else {
    visit.live = live;
    if (!visit.left) { visit.last = now; visit.left = now; }
  }
  keepVisit();
};
window.addEventListener('pagehide', leave);
document.addEventListener('visibilitychange', async () => {
  if (document.hidden) { leave(); return; }
  if (!visitCtx) return;
  const ended = resumeVisit(entries());
  if (ended) {
    try { await showFresh(visitCtx); } catch { /* keep what is shown */ }
  }
  visitCtx.redraw();
});

const reasons = [
  ['failed', 'failed'], ['needs', 'needs you'], ['answer', 'new answer'], ['finished', 'finished'],
  ['landed', 'landed'], ['research', 'research'], ['new', 'new post'],
];
const priority = (item) => {
  switch (item.kind) {
    case 'problem': return 0;
    case 'call': return item.problem ? 0 : hasCallAnswer(item) ? 2 : 1;
    case 'chose': return item.problem ? 0 : 2;
    case 'done': return 3;
    case 'landed': return 4;
    case 'research': return 5;
    default: return 6;
  }
};
const visitHref = (item) => '#' + (['research', 'mockup', 'note'].includes(item.kind) ? 'research' : 'post') + '/' + encodeURIComponent(item.id);
const visitRow = (item) => {
  const [why, label] = reasons[priority(item)];
  return `<li class="visit-row"><a class="visit-link" href="${esc(visitHref(item))}"><span class="visit-why" data-why="${esc(why)}">${esc(label)}</span><span class="visit-name">${esc(item.title ?? '')}</span><span class="visit-proj">${esc(item.project ?? '')}</span></a></li>`;
};
const visitBlock = (ctx) => {
  visitCtx = ctx;
  const all = entries();
  if (!document.hidden) resumeVisit(all);
  if (!visit?.seen) return '';
  const changed = [];
  for (const [key, item] of all) {
    if (Object.prototype.hasOwnProperty.call(visit.seen, key)) {
      if (visit.seen[key] !== sigOf(item)) changed.push({ item, key });
    } else if (item.at ? item.at >= visit.ended : true) changed.push({ item, key });
  }
  if (!changed.length) return '';
  changed.sort((a, b) => priority(a.item) - priority(b.item) || (b.item.at ?? 0) - (a.item.at ?? 0) || String(a.item.id).localeCompare(String(b.item.id)));
  const feedKeys = new Set([...items, ...visitNew].map(keyOf));
  const pendingKeys = new Set(visitNew.map(keyOf));
  const days = Math.floor((Date.now() - visit.ended) / DAY);
  const when = days < 1 ? ago(visit.ended) : `${count(days, 'day')} ago`;
  const rest = changed.length - VISIT_ROWS;
  return `<section class="visit" aria-label="Since your last visit">
    <div class="visit-head"><span class="visit-title">Since your last visit</span><span class="visit-when">${esc(when)}</span><button class="btn visit-seen" data-act="visitseen">Seen</button></div>
    <ol class="visit-list">${changed.slice(0, VISIT_ROWS).map(({ item }) => visitRow(item)).join('')}</ol>
    ${rest > 0 ? `<button class="btn visit-more" data-act="visitmore" data-id="${esc(changed[VISIT_ROWS].item.id)}" data-feed="${feedKeys.has(changed[VISIT_ROWS].key) ? '1' : '0'}" data-href="${esc(visitHref(changed[VISIT_ROWS].item))}" data-pending="${pendingKeys.has(changed[VISIT_ROWS].key) ? '1' : '0'}">${esc(rest)} more</button>` : ''}</section>`;
};

// A question comes as a call; in the feed it is a row like any other.
const entry = ({ post: item, call }) => item ?? {
  ...call, kind: call.state === 'open' ? 'call' : 'chose', body: '', replies: call.replies ?? 0, votes: call.votes ?? { mine: null },
};
const read = async (ctx, params) => {
  const page = await ctx.get('posts', params);
  return { items: page.items.map(entry), next: page.next };
};

// A page holds every row from the top down to its last one, so a shown row that is not older than that last row and
// that the page lacks was taken back. Older rows stay while `next` says more come: the page does not reach them.
// The order is the server's: newest first, ties by id (feed_posts.rs, `Cursor::older`).
const dropTakenBack = (list, page) => {
  const shown = new Set(page.items.map((item) => item.id));
  const last = page.items.at(-1);
  const older = (item) => item.at < last.at || (item.at === last.at && String(item.id) < String(last.id));
  return list.filter((item) => shown.has(item.id) || (page.next && older(item)));
};

/// Reads the newest posts. A post already shown changes in place; newer ones are only counted.
export async function loadFeed(ctx) {
  try {
    const away = visit?.left && Date.now() - visit.left >= VISIT_GAP;
    const page = await read(ctx);
    const at = new Map(items.map((item, n) => [item.id, n]));
    for (const item of page.items) if (at.has(item.id)) items[at.get(item.id)] = item;
    items = dropTakenBack(items, page);
    if (!items.length || away) {
      ({ items, next } = page);
      waiting = 0;
      visitNew = [];
    } else {
      visitNew = page.items.filter((item) => !items.some((shown) => shown.id === item.id) && item.at >= items[0].at);
      waiting = (await ctx.get('posts', { since: `${items[0].at}:${items[0].id}` })).new;
    }
    loaded = true;
    failed = '';
  } catch (error) {
    failed = error.message;
  }
}

/// Puts the newer posts at the top. With more of them than one answer holds, the list starts again.
export async function showFresh(ctx) {
  const page = await read(ctx);
  const known = new Set(items.map((item) => item.id));
  if (page.items.some((item) => known.has(item.id))) items = dropTakenBack([...page.items.filter((item) => !known.has(item.id) && item.at >= items[0].at), ...items], page);
  else ({ items, next } = page);
  waiting = 0;
  visitNew = [];
}

const loadOlder = async (ctx) => {
  if (loading || !next) return;
  loading = true;
  ctx.redraw();
  try {
    const page = await read(ctx, { after: next });
    const known = new Set(items.map((item) => item.id));
    items.push(...page.items.filter((item) => !known.has(item.id)));
    next = page.next;
    failed = '';
  } catch (error) {
    failed = error.message;
  }
  loading = false;
  ctx.redraw();
};

/// The time of the newest post of each project.
export const newest = () => {
  const at = {};
  for (const item of items) at[item.project] = Math.max(at[item.project] ?? 0, item.at);
  return at;
};

/// A thing to try that he opened from TRY THIS or its row stays in the feed, marked.
export const markOpened = (id) => {
  for (const item of items) if (item.id === id) item.tried = 'opened';
};

// An open question is drawn in full in NEEDS YOU, so here it is a line that leads there.
const row = (ctx, item) => post(ctx, item, {
  votes: HAS_ARROWS.includes(item.kind) ? undefined : votes(ctx, { ...item, kind: 'done' }),
  go: item.kind === 'call' ? `<button class="btn" data-act="jump" data-q="${esc(item.id)}">Answer above ↑</button>` : '',
});

const foot = () => {
  if (failed) return `<p class="why-not">The feed can’t be read: ${esc(failed)} <button class="link" data-act="${loaded ? 'feedmore' : 'feedagain'}">Try again</button></p>`;
  if (!loaded) return '<p class="sub">Loading the feed…</p>';
  if (!items.length) return '<div class="empty"><p class="v">Nothing has happened yet.</p><p>Finished work, your answers and what needs you appear here and stay.</p></div>';
  if (loading) return '<p class="sub" role="status">Loading older posts…</p>';
  if (next) return '<button class="btn" data-act="feedmore">Show older</button>';
  return `<p class="sub">That is everything: ${count(items.length, 'post')}.</p>`;
};

export const feedSection = (ctx) => `<section class="feed-s" aria-label="Feed">${visitBlock(ctx)}${head('FEED', 'every project, newest first')}
  <div class="fresh" aria-live="polite">${waiting ? `<button class="btn primary" data-act="feednew">${waiting} new ↑</button>` : ''}</div>
  <ol class="posts feed">${items.map((item) => row(ctx, item)).join('')}</ol>
  <div class="feed-foot">${foot()}</div></section>`;

export const feedAct = {
  visitseen: (el, ctx) => {
    const now = Date.now();
    const live = sigs(entries());
    visit = { seen: live, live, ended: now, last: now, left: 0 };
    keepVisit();
    ctx.redraw();
  },
  visitmore: async (el, ctx) => {
    const id = CSS.escape(el.dataset.id);
    const selector = `.feed-s .post[data-row="${id}"], #view [data-row="${id}"]`;
    let target = document.querySelector(selector);
    if (!target && el.dataset.feed === '1') {
      if (el.dataset.pending === '1') {
        await showFresh(ctx);
        target = document.querySelector(selector);
      }
      for (let page = 0; !target && next && page < 30; page++) {
        await loadOlder(ctx);
        target = document.querySelector(selector);
        if (failed) break;
      }
    }
    if (target) target.scrollIntoView({ block: 'start' });
    else if (el.dataset.feed !== '1' && el.dataset.href) { ctx.go(el.dataset.href); return; }
    else (document.querySelector('.home .qs') ?? document.querySelector('.feed-s'))?.scrollIntoView({ block: 'start' });
  },
  feedmore: (el, ctx) => loadOlder(ctx),
  feedagain: async (el, ctx) => {
    await loadFeed(ctx);
    ctx.redraw();
  },
};

// Older posts load as he nears the foot: the button presses itself.
window.addEventListener('scroll', () => {
  const button = document.querySelector('.feed-foot [data-act="feedmore"]');
  if (!failed && button?.offsetParent && button.getBoundingClientRect().top < window.innerHeight + AHEAD) button.click();
}, { passive: true });

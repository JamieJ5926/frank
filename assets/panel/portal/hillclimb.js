// Hillclimb: a project's experiment ledger. The newest run on top, then a line graph of each result's value in order.
// GET /api/hillclimb?project=<key> answers { ledger, at, metric?, target?, best?, rows, run? }. ledger is the ledger's
// folder name, or null when the project has nothing to show. rows are in order: { id, what, after, value, verdict },
// where value is a number or null and verdict is 'kept', 'reverted' or 'other'. best is the index into rows of the best
// kept row, absent when there is no target. run is present only while a run is open: { id, what, startedAt, line?,
// value?, lineAt? }, with startedAt an ISO 8601 string.
import { esc, toast } from './lib.js';

const RUN_MS = 3000; // a refresh while a run is going
const IDLE_MS = 15000; // a refresh otherwise
const W = 420;
const H = 160;
const PAD = { l: 44, r: 12, t: 12, b: 22 };

let timer = null;
let failing = ''; // the last refresh's error, so a repeated one is not toasted again
let visit = 0; // bumped by every load and by stop(); an answer that comes back under an older one touches nothing

const showing = (key) => location.hash.startsWith(`#project/${encodeURIComponent(key)}/hillclimb`);

// A value to four significant figures; '—' when there is none.
const num = (v) => (Number.isFinite(v) ? String(Number(v.toPrecision(4))) : '—');

// The time since a run started, in words: "40 s", "12 min", "3 h 5 min".
function elapsed(ms) {
  const s = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (s < 60) return `${s} s`;
  const m = Math.floor(s / 60);
  return m < 60 ? `${m} min` : `${Math.floor(m / 60)} h ${m % 60} min`;
}

function runBlock(run) {
  if (!run) return '';
  // startedAt is the ledger's free-text cell as written: when it is not a date there is no elapsed time to show
  const since = Date.parse(run.startedAt);
  return `<div class="hc-run"><p><span class="hc-val">${num(run.value)}</span> <span class="sub">${esc(run.id)}</span> ${esc(run.what)}</p>
    ${Number.isFinite(since) ? `<p class="sub">${esc(elapsed(since))} since it started</p>` : ''}${run.line ? `<p class="hc-line">${esc(run.line)}</p>` : ''}</div>`;
}

// The line graph: rows in order along x, values up y. Kept dots are filled, reverted ones hollow, the others grey;
// the best row is ringed, and the target is a thin line when there is one.
function graph(data, valued) {
  const { rows } = data;
  const values = valued.map((r) => r.value);
  if (Number.isFinite(data.target)) values.push(data.target);
  let lo = Math.min(...values);
  let hi = Math.max(...values);
  if (hi === lo) {
    lo -= 1;
    hi += 1; // one value, or all alike: a band to draw in, not a zero-height axis
  }
  const iw = W - PAD.l - PAD.r;
  const ih = H - PAD.t - PAD.b;
  const x = (i) => PAD.l + (rows.length < 2 ? iw / 2 : (i * iw) / (rows.length - 1));
  const y = (v) => PAD.t + ((hi - v) * ih) / (hi - lo);
  const count = `${valued.length} results have a number`; // a row with no value, such as a start row, is no result
  const caption = data.metric ? `${data.metric} · ${count}` : count;
  const points = rows.flatMap((r, i) => (Number.isFinite(r.value) ? [`${x(i)},${y(r.value)}`] : []));
  const dots = rows.map((r, i) => {
    if (!Number.isFinite(r.value)) return '';
    return `<circle class="hc-dot ${r.verdict}" cx="${x(i)}" cy="${y(r.value)}" r="4"><title>${esc(`${r.id} ${num(r.value)} ${r.what ?? ''}`.trim())}</title></circle>`;
  }).join('');
  const best = rows[data.best]; // the server's best kept row, by its index, and only a row with a value gets a ring
  const ring = Number.isFinite(best?.value) ? `<circle class="hc-best" cx="${x(data.best)}" cy="${y(best.value)}" r="8"/>` : '';
  const target = Number.isFinite(data.target)
    ? `<line class="hc-target" x1="${PAD.l}" x2="${W - PAD.r}" y1="${y(data.target)}" y2="${y(data.target)}"/>` : '';
  const grid = [hi, (hi + lo) / 2, lo].map((v) => `<line class="hc-grid" x1="${PAD.l}" x2="${W - PAD.r}" y1="${y(v)}" y2="${y(v)}"/>
    <text x="${PAD.l - 6}" y="${y(v) + 4}" text-anchor="end">${num(v)}</text>`).join('');
  return `<figure class="hc-fig"><svg class="hc-graph" viewBox="0 0 ${W} ${H}" role="img" aria-label="${esc(caption)}">
    ${grid}<line class="hc-axis" x1="${PAD.l}" x2="${PAD.l}" y1="${PAD.t}" y2="${H - PAD.b}"/>
    <line class="hc-axis" x1="${PAD.l}" x2="${W - PAD.r}" y1="${H - PAD.b}" y2="${H - PAD.b}"/>
    ${target}<polyline class="hc-path" points="${points.join(' ')}"/>${dots}${ring}</svg>
    <figcaption class="sub">${esc(caption)}</figcaption></figure>`;
}

// The graph when any result has a number; otherwise the newest row's text alone.
function body(data) {
  const valued = data.rows.filter((r) => Number.isFinite(r.value));
  if (valued.length) return graph(data, valued);
  const last = data.rows.at(-1);
  return last ? `<p class="hc-last">${esc(last.what)}</p>` : '<p class="none">This ledger has no results yet.</p>';
}

function view(ctx, data) {
  if (!data.ledger) return '<p class="none">This project has no Hillclimb ledger Frank can read: a decision.tsv with a header row.</p>';
  return `<section class="hc">${runBlock(data.run)}${body(data)}</section>`;
}

// One object per project for the page's life. A redraw hands back the object its context was built with, so every
// load and every refresh writes to this one, never to an older object the cache still holds.
const held = new Map();

// Makes the project's object hold the answer: a key the answer no longer has, such as the run once it closes, goes too.
function replace(data, next) {
  for (const key of Object.keys(data)) delete data[key];
  Object.assign(data, next);
}

async function load(ctx) {
  const token = ++visit;
  const next = await ctx.get('hillclimb', { project: ctx.project });
  // an answer for a project he has left, or from a visit he has since left, touches nothing: not the timer, which belongs to the visit he is on
  if (token !== visit || !showing(ctx.project)) return next;
  const data = held.get(ctx.project) ?? {};
  replace(data, next);
  held.set(ctx.project, data);
  refreshLater(ctx, data, token);
  return data;
}

// The next refresh: every 3 s while a run is going, else every 15 s. It fetches nothing while the page is hidden,
// and it ends once he has left this project's Hillclimb tab. The numbers change in place.
function refreshLater(ctx, data, token) {
  clearTimeout(timer);
  timer = setTimeout(async () => {
    timer = null;
    if (document.hidden || !showing(ctx.project)) return;
    try {
      const next = await ctx.get('hillclimb', { project: ctx.project });
      if (token !== visit) return; // answered under a visit he has left: it is not this page's
      if (showing(ctx.project)) {
        replace(data, next);
        failing = '';
        ctx.redraw();
      }
    } catch (e) {
      if (token !== visit || !showing(ctx.project)) return; // a failure for a project he has left is none of this page's
      if (failing !== e.message) toast(e.message);
      failing = e.message;
    }
    if (showing(ctx.project)) refreshLater(ctx, data, token);
  }, data.run ? RUN_MS : IDLE_MS);
}

// Ends the refresh, because the page is hidden. The next load of the tab arms it again.
export function stop() {
  visit++;
  clearTimeout(timer);
  timer = null;
}

export default { name: 'hillclimb', load, view };

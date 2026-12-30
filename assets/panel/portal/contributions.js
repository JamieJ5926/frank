// A read-only queue. A named subpage uses the same snapshot; only a number asks for a draft.
import { ago, clock, esc, head, toast } from './lib.js';

const WHO = { you: 'You', us: 'Us', maintainer: 'Maintainer', checking: 'Checking', all: 'All' };
let filter = 'all';
const numeric = (id) => /^\d+$/.test(id);
const load = (ctx) => ctx.get('contributions', { project: ctx.project, ...(numeric(ctx.id) ? { id: ctx.id } : {}) });
const page = (ctx) => `#project/${encodeURIComponent(ctx.project)}/contributions`;
const count = (n) => Number.isInteger(n) && n >= 0 ? String(n) : '—';
const age = (at) => Number.isFinite(at) && at > 0 ? `<span title="${esc(clock(at))}">${esc(ago(at))}</span>` : 'unknown';
const hours = (n) => Number.isFinite(n) && n >= 0 ? (n < 0.01 ? '< 0.01 h' : `${Number(n.toFixed(2))} h`) : '—';
const owner = (pr) => ['you', 'us', 'maintainer'].includes(pr.who) ? pr.who : 'checking';
const chip = (pr) => `<span class="pr-who ${owner(pr)}">${WHO[owner(pr)]}</span>`;
const github = (url, label) => /^https:\/\/github\.com\//i.test(url) ? `<a href="${esc(url)}" target="_blank" rel="noopener">${label}</a>` : '';
const notes = (items) => (Array.isArray(items) ? items : []).map((text) => `<p class="why-not">${esc(text)}</p>`).join('');

function links(ctx, pr, draft = false) {
  const actions = [github(pr.compareUrl, 'Compare'),
    draft && numeric(pr.number) ? `<a href="${page(ctx)}/${pr.number}">Read draft</a>` : '',
    github(pr.evidence?.threadUrl, 'Thread'), github(pr.evidence?.checksUrl, 'Checks'), github(pr.url, 'GitHub')];
  return actions.some(Boolean) ? `<span class="pr-links">${actions.join('')}</span>` : '';
}

function summary(ctx, data) {
  const checking = data.checking || data.state === 'checking' || data.state === 'unknown';
  const counts = [['open', 'Open'], ['prepared', 'Prepared'], ['merged', 'Merged']].map(([key, label]) =>
    `<a href="${page(ctx)}${key === 'open' ? '' : '/' + key}">${label} <b>${count(data.counts?.[key])}</b></a>`).join('');
  return `<div><p class="sub">${checking ? 'Checking · ' : ''}Checked ${age(data.checkedAt)}</p>
    <div class="pr-counts">${counts}</div>${notes(data.incomplete)}${notes(data.local?.missing?.map((name) => `Missing: ${name}`))}</div>`;
}

function list(rows, render, empty) {
  if (!rows) return '<p class="sub">Checking…</p>';
  return rows.length ? `<ol class="files">${rows.map(render).join('')}</ol>` : `<p class="sub">${empty}</p>`;
}

function row(ctx, pr, reason, when, draft = false, extra = '') {
  const title = `#${count(pr.number)} ${esc(pr.title || '—')}`;
  return `<li class="pr-row" data-row="${esc(pr.number)}">
    <a class="pr-title" href="${page(ctx)}/${encodeURIComponent(pr.number)}" title="${title}">${title}</a>
    <span class="pr-state">${reason}</span><span class="pr-tail"><span class="sub">${when}</span>${links(ctx, pr, draft)}</span>${extra}</li>`;
}

function requests(ctx, data, prepared) {
  const bar = Object.entries(WHO).map(([key, label]) => `<button data-act="prFilter" data-v="${key}" aria-pressed="${filter === key}">${label}</button>`).join('');
  const update = prepared ? `<p>Prepared ${count(data.counts?.prepared)} updates to open requests. None sent by this page.</p>` : '';
  const open = new Map(data.open?.map((pr) => [pr.number, pr]));
  const rows = prepared ? data.prepared?.map((item) => ({ ...open.get(item.number), ...item })) : data.open;
  const shown = filter === 'all' ? rows : rows?.filter((pr) => owner(pr) === filter);
  const empty = filter !== 'all' ? 'No requests match this filter.' : prepared ? 'No updates prepared.' : 'No open pull requests.';
  const unknown = prepared && data.prepared === null && data.checkedAt != null;
  const pending = prepared && data.prepared === null && data.checkedAt == null;
  return `${update}<div class="tags" role="group" aria-label="Who is next">${bar}</div>${unknown ? '<p class="sub">Unknown: the project folder has no status.md or prepared/ folder.</p>' : pending ? '<p class="sub">Checking…</p>' : list(shown, (pr) => {
    const why = esc(pr.why || 'Checking');
    const would = prepared && pr.wouldPost ? `<span class="sub pr-would">Would post: ${esc(pr.wouldPost)}</span>` : '';
    return row(ctx, pr, `${chip(pr)}<span class="pr-why" title="${why}">${why}</span>`, age(prepared ? pr.preparedAt : pr.createdAt), prepared || pr.prepared, would);
  }, empty)}`;
}

function merged(ctx, data) {
  return `<p>Median from opening to merge: <b>${esc(hours(data.mergedMedianHours))}</b> · ${count(data.mergedWithTimes)} timed</p>
    ${list(data.merged, (pr) => row(ctx, pr, `<span>${esc(hours(pr.hours))} to merge</span>`, age(pr.mergedAt)), 'No merged requests.')}
    <section>${head('CLOSED WITHOUT MERGE', count(data.counts?.closed))}
    ${list(data.closed, (pr) => row(ctx, pr, '', age(pr.closedAt)), 'No requests closed without merging.')}</section>`;
}

function nextIssue(data) {
  const issue = data.next;
  const checked = issue?.checkedAt || data.nextCheckedAt;
  return `<article class="doc told">${issue ? `<h2>#${count(issue.number)} ${esc(issue.title)}</h2>
    <p>${esc(issue.reason || 'Checking')}</p><p class="warn">${esc(issue.caveat || 'Check for overlap')}</p>${github(issue.url, 'Read issue')}`
    : `<p>${checked ? 'No issue suggested.' : 'Checking…'}</p>`}<p class="sub">Checked ${age(checked)}</p></article>`;
}

function detail(ctx, pr) {
  if (!pr.kind) return `<p class="sub">Checking… · Checked ${age(pr.checkedAt)}</p>${notes(pr.incomplete)}`;
  const prepared = pr.prepared;
  const draft = prepared?.draft;
  const active = pr.kind === 'open' || pr.kind === 'prepared';
  const facts = [['Local head', pr.localHead], ['Published head', pr.publishedHead], ['Would post', prepared?.wouldPost], ['Proof base', prepared?.proofBase], ['Checks', pr.checkNote || pr.checks]];
  const missing = prepared?.missingFile ? 'Draft file missing.' : 'No draft available.';
  return `<article class="doc"><p class="back"><a href="${page(ctx)}">← Pull requests</a></p>
    <h2>#${count(pr.number)} ${esc(pr.title)}</h2>
    <p class="sub">${pr.checking ? 'Checking · ' : ''}Checked ${age(pr.checkedAt)}</p>
    ${active ? `<p>${chip(pr)} ${esc(pr.why || 'Checking')}</p>` : `<p>${pr.kind === 'merged' ? `Merged in ${esc(hours(pr.hours))}` : 'Closed without merge'}</p>`}
    ${links(ctx, pr)}${notes(pr.incomplete)}<dl class="facts">${facts.map(([key, value]) => `<dt>${key}</dt><dd>${esc(value || '—')}</dd>`).join('')}
    <dt>Proof age</dt><dd>${age(prepared?.preparedAt)}${prepared?.recheck ? ' · Recheck proof base' : ''}</dd></dl>
    ${notes(pr.notes)}${notes(prepared?.missing?.map((item) => `Missing: ${item}`))}
    ${draft ? `<section>${head('DRAFT', '', '<button class="btn" data-act="prCopy">Copy text</button>')}<div class="pr-draft">${esc(draft)}</div></section>` : `<p class="sub">${missing}</p>`}</article>`;
}

function view(ctx, data) {
  const body = numeric(ctx.id) ? detail(ctx, data) : summary(ctx, data) + (ctx.id === 'merged' ? merged(ctx, data)
    : ctx.id === 'next' ? nextIssue(data) : requests(ctx, data, ctx.id === 'prepared'));
  return `<div class="contributions">${body}</div>`;
}

export function column(ctx, data) {
  const g = data.github;
  if (!g) return '';
  return `<section>${head('GITHUB READS')}<p>${count(g.requestsLastHour)} of ${count(g.hourlyCap)} this hour</p>
    <p class="sub">Last request ${age(g.lastRequestAt)}</p><p class="sub">Local files checked ${age(data.local?.folderReadAt)}</p></section>`;
}

export default {
  name: 'contributions', load, view, column,
  act: {
    prFilter(el, ctx) { filter = el.dataset.v; ctx.redraw(); },
    async prCopy(el, ctx) {
      try {
        await navigator.clipboard.writeText(ctx.data.prepared.draft);
        toast('Draft copied.');
      } catch {
        toast('Could not copy. Select the draft text to copy it.');
      }
    },
  },
};

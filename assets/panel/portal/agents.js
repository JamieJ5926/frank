import { ago, colour as shade, count, esc, head, money, stateMark, toast } from './lib.js';
import { allowanceMini } from './costs.js';
import { machineState } from './machines.js';

// Agents: who works on what, one agent's steps and helpers in the drawer, tell it something, stop it.
// Changed rows are patched one by one. The drawer is patched part by part, so the line he is typing stays.
// The right column says how many run, on which machines, and what is left of each allowance.

const OPEN_KEY = 'frankPortalAgentsOpen';
function openedJobs() {
  try {
    const ids = JSON.parse(sessionStorage.getItem(OPEN_KEY));
    if (Array.isArray(ids)) return new Set(ids);
  } catch { /* Storage is optional. */ }
  return new Set();
}

const S = {
  opened: openedJobs(),
  data: null, agents: new Map(), projects: [], filter: 'all', detail: false, finished: false,
  open: null, one: null, more: false, all: false, asking: null, told: {}, note: {},
  machines: null, costs: null, down: false,
};

const ENDED = ['done', 'failed', 'stopped'];
const STEPS_SHOWN = 8;
const over = (a) => ENDED.includes(a.state);
const needsLook = (a) => a.state === 'failed' || a.state === 'stuck';
const today = (at) => at >= new Date().setHours(0, 0, 0, 0);

const lasted = (ms) => {
  const min = Math.max(0, Math.floor(ms / 60000));
  if (min < 1) return '<1 min';
  return min < 60 ? `${min} min` : `${Math.floor(min / 60)} h ${String(min % 60).padStart(2, '0')} min`;
};
const timeText = ({ state, started, since }, bare = false) => {
  if (state === 'failed' && +since) {
    const age = Date.now() - since;
    const ago = age < 60000 ? 'just now' : `${lasted(age)} ago`;
    return bare ? ago : `failed ${ago}`;
  }
  const end = ENDED.includes(state) ? +since : Date.now();
  return +started && end ? lasted(end - started) : '—';
};
const time = (a, bare = false) => `<span class="num" data-state="${esc(a.state)}" data-started="${a.started ?? 0}" data-since="${a.since ?? 0}"${bare ? ' data-bare="1"' : ''}>${esc(timeText(a, bare))}</span>`;

const projectOf = (key) => S.projects.find((p) => p.key === key);
const colour = (key) => esc(shade(projectOf(key)));
const projectLink = (key, tab = '') => {
  const p = projectOf(key);
  return p ? `<a class="pn" style="--p:${colour(key)}" href="#project/${esc(key)}${tab}">${esc(p.name)}</a>`
    : '<span class="pn" style="--p:var(--accent)">No project</span>';
};
const tokens = (n) => (n < 1000 ? String(n) : n < 1e6 ? `${Math.floor(n / 1000)}k` : `${(n / 1e6).toFixed(1)}M`);
const helperWord = (n) => `${n} ${n === 1 ? 'helper' : 'helpers'}`;
// Text between backticks in a chat reply or a report shows as inline code, escaped first.
const withCode = (text) => esc(text).replace(/`([^`]+)`/g, '<code>$1</code>');

// The frame may draw the middle and the right column in either order, so both read the loaded data through here.
function take(data) {
  if (!data || S.data === data) return;
  S.data = data;
  S.agents = new Map(data.agents.map((a) => [a.id, a]));
  S.projects = data.projects;
}

// ---------- the list ----------

// The browser lays out a row only when it is near the screen, so 200 rows open as fast as 20.
const lazy = (height) => `content-visibility:auto;contain-intrinsic-size:auto ${height}px`;

// Attach descendants before filtering or grouping, even when their state differs from the job's.
function jobs(all) {
  const here = new Set(all.map((a) => a.id));
  const under = new Map();
  const roots = [];
  for (const a of all) {
    const earlier = a.state === 'failed' && here.has(a.successor);
    const parent = earlier ? a.successor : a.parent;
    if (!here.has(parent)) {
      roots.push(a);
      continue;
    }
    if (!under.has(parent)) under.set(parent, []);
    under.get(parent).push({ a, earlier });
  }
  return roots.map((root) => {
    const folded = [];
    const walk = (parent, depth) => {
      for (const child of under.get(parent) ?? []) {
        folded.push({ ...child, depth });
        walk(child.a.id, depth + 1);
      }
    };
    walk(root.id, 1);
    return { ...root, folded, active: folded.some(({ a }) => !over(a)) };
  });
}

function mainRow(a, depth = 0) {
  const id = esc(a.id);
  const folded = a.folded ?? [];
  const tries = folded.filter((r) => r.earlier).length;
  const helpers = folded.length - tries;
  const working = folded.filter((r) => r.a.state === 'working').length;
  const counts = [];
  if (helpers) counts.push(`${helperWord(helpers)}, ${working} working`);
  if (tries) counts.push(tries === 1 ? '1 earlier try' : `${tries} earlier tries`);
  const label = counts.join(', ');
  const expanded = S.opened.has(a.id);
  const toggle = label ? `<button class="ag-fold" data-act="fold" data-n="${id}" aria-expanded="${expanded}" aria-label="${expanded ? 'Hide' : 'Show'} ${label}">${expanded ? '▾' : '▸'}</button>` : '';
  const detail = S.detail;
  const height = detail ? (depth ? 44 : 82) : (depth ? 29 : 52);
  return `<li data-row="${id}"${depth ? ' class="helper"' : ''} style="${lazy(height)};--depth:${depth}">${toggle}
    <button class="ag" data-act="agent" data-n="${id}" aria-expanded="${S.open === a.id}">
      ${stateMark(a.state)}<span class="v">${esc(a.title || a.job)}</span>
      <span class="ag-model">${esc(a.model ?? '')}</span>${time(a)}<span class="num ag-tokens"${depth === 0 && !a.parent && (helpers || a.helpers) ? ' title="Includes its helpers"' : ''}>${a.tokens ? tokens(a.tokens) : '—'}</span>
      ${depth ? '' : `<span class="sub ag-sub"><span>${esc(a.doing)}</span>${label ? `<span class="nw">· ${label}</span>` : ''}</span>`}</button>
    ${detail ? `<div class="ag-more">${[a.name, a.exact, a.id, label].filter(Boolean).map(esc).join(' · ')}</div>` : ''}</li>`;
}

function ordered(list) {
  const out = [];
  for (const job of list) {
    out.push({ id: job.id, html: mainRow(job) });
    if (S.opened.has(job.id)) {
      for (const { a, depth } of job.folded) out.push({ id: a.id, html: mainRow(a, depth) });
    }
  }
  return out;
}

// The markup each row and each part of the page was last drawn from, so an event redraws only what differs.
const drawn = new Map();
let partsDrawn = new WeakMap();

function agentRows(list) {
  const rows = ordered(list);
  for (const row of rows) drawn.set(row.id, row.html);
  return `<ul class="agents">${rows.map((r) => r.html).join('')}</ul>`;
}

const states = ['Needs a look', 'Working', 'Waiting'];
const needsLookJob = (job) => needsLook(job) || job.folded.some((r) => !r.earlier && needsLook(r.a));
const groupOf = (a) => needsLookJob(a) ? states[0] : a.state === 'waiting' ? states[2] : states[1];

function groups(project) {
  const all = jobs([...S.agents.values()].filter((a) => !project || a.project === project));
  const current = all.filter((a) => !over(a) || a.active || a.state === 'failed');
  const shown = S.filter === 'attention' ? current.filter(needsLookJob) : current;
  const ended = S.filter === 'attention' ? [] : all.filter((a) => (a.state === 'done' || a.state === 'stopped') && !a.active && today(a.since)).sort((a, b) => b.since - a.since);
  const keys = project ? [project] : [...S.projects.map((p) => p.key), ''];
  const lists = [];
  for (const key of keys) {
    const rows = shown.filter((a) => a.project === key);
    let first = !project;
    for (const state of states) {
      const list = rows.filter((a) => groupOf(a) === state);
      if (!list.length) continue;
      lists.push({ key: `${key}/${state}`, project: key, state, list, heading: first ? head(projectLink(key, '/agents'), `${running(rows)} running`) : '' });
      first = false;
    }
  }
  return { current, lists, ended };
}

const running = (list) => list.filter((a) => !over(a) || a.active).length;
const groupHead = (g) => g.heading + head(g.state, String(g.list.length));
const foldText = (n) => `${S.finished ? 'Hide' : 'Show'} the ${n} that finished today`;

function summary(current) {
  let failed = 0;
  let stuck = 0;
  const tally = (a) => {
    if (a.state === 'failed') failed++;
    if (a.state === 'stuck') stuck++;
  };
  for (const job of current) {
    tally(job);
    for (const r of job.folded) if (!r.earlier) tally(r.a);
  }
  const parts = [`${running(current)} running`];
  if (failed) parts.push(`<span class="bad">${failed} failed</span>`);
  if (stuck) parts.push(`<span class="warn">${stuck} stuck</span>`);
  return parts.join(' · ');
}

const toolbar = (current) => `<p>${summary(current)}</p><span class="grow"></span>
  <div class="toggle" role="group" aria-label="Show">
    <button data-act="filter" data-v="all" aria-pressed="${S.filter === 'all'}">All</button>
    <button data-act="filter" data-v="attention" aria-pressed="${S.filter === 'attention'}">Needs a look <span>${current.filter(needsLookJob).length}</span></button></div>
  <button class="btn" data-act="detail" aria-pressed="${S.detail}">${S.detail ? 'Hide' : 'Show'} detail</button>`;

function nothing(project, current) {
  if (S.filter === 'attention' && current.length) {
    return '<div class="empty"><p class="v">All agents are fine.</p><p>Nothing has failed or got stuck.</p></div>';
  }
  const p = projectOf(project);
  return `<div class="empty"><p class="v">Nothing is running${p ? ` for ${esc(p.name)}` : ''}.</p><p>Post a job and an agent starts on it.</p>
    ${p ? `<p><a class="btn" href="#project/${esc(p.key)}/posts">Write a job</a></p>` : ''}</div>`;
}

const COLUMNS = `<div class="ag ag-h" aria-hidden="true"><span>state</span><span>what it is doing</span>
  <span class="ag-model">model</span><span class="num">time</span><span class="num ag-tokens">tokens</span></div>`;

function lists(project, { current, lists: shown, ended }) {
  drawn.clear();
  return `${shown.length ? COLUMNS : nothing(project, current)}${shown.map((g) => `<section data-group="${esc(g.key)}" style="--p:${colour(g.project)}">
      <div data-part="group">${groupHead(g)}</div>${agentRows(g.list)}</section>`).join('')}
    ${ended.length ? `<section data-group="ended"><button class="link" data-act="finished" aria-expanded="${S.finished}">${foldText(ended.length)}</button>${S.finished ? agentRows(ended) : ''}</section>` : ''}`;
}

// The computers in a line above the list: each name and its state, with the link to Machine and settings.
const machines = () => (S.machines ?? []).filter((m) => m.id !== 'queue');
const machineLine = () => `<p class="setup-line">${machines().map((m) => {
  const { level, word } = machineState(m, S.down);
  return `<span><span class="v">${esc(m.name)}</span> <span class="lv ${level}">${esc(word)}</span></span>`;
}).join('')}<a href="#setup">Machine and settings →</a></p>`;

function screen(ctx, project) {
  const grouped = groups(project);
  return withDrawer(`<div data-agents="${esc(project)}">${project ? '' : machineLine()}<div class="toolbar" data-part="toolbar">${toolbar(grouped.current)}</div>
  <div class="agents-s" data-part="lists">${lists(project, grouped)}</div></div>`, ctx);
}

const agentsScreen = (ctx) => screen(ctx, '');
const agentsTab = (ctx, key) => screen(ctx, key);

// ---------- changing what is on the page ----------

const page = () => document.querySelector('[data-agents]');

function restoreFocus(el, held) {
  if (!held?.act) return;
  const v = held.v ? `[data-v="${CSS.escape(held.v)}"]` : '';
  const n = held.n ? `[data-n="${CSS.escape(held.n)}"]` : '';
  el.querySelector(`[data-act="${CSS.escape(held.act)}"]${v}${n}`)?.focus({ preventScroll: true });
}

function setPart(root, name, html) {
  const el = root?.querySelector(`[data-part="${name}"]`);
  // the browser rewrites markup it is given, so what was last set is compared, not what it reads as
  if (!el || partsDrawn.get(el) === html) return;
  const held = el.contains(document.activeElement) ? document.activeElement.dataset : null;
  el.innerHTML = html;
  el.hidden = !html;
  partsDrawn.set(el, html);
  restoreFocus(el, held);
}

// Brings one <ul> to the wanted rows: a row that differs is replaced, a new one put in, a gone one taken out.
function patchList(ul, wanted) {
  const have = new Map([...ul.children].map((li) => [li.dataset.row, li]));
  let at = ul.firstElementChild;
  for (const row of wanted) {
    let li = have.get(row.id);
    have.delete(row.id);
    if (!li || drawn.get(row.id) !== row.html) {
      const box = document.createElement('template');
      box.innerHTML = row.html;
      const made = box.content.firstElementChild;
      drawn.set(row.id, row.html);
      if (li) {
        if (at === li) at = made;
        li.replaceWith(made);
      }
      li = made;
    }
    if (li === at) at = at.nextElementSibling;
    else ul.insertBefore(li, at);
  }
  for (const [id, li] of have) {
    li.remove();
    drawn.delete(id);
  }
}

// The right column: how many agents run, each computer's state and count, and what is left of each allowance.
function columnHtml(project) {
  const running = [...S.agents.values()].filter((a) => !over(a)).length;
  const lines = machines().map((m) => {
    const { level, word } = machineState(m, S.down);
    // on a project's tab it is that project's agents on the computer
    const n = project ? ((m.on ?? []).find((o) => o.project === project)?.agents ?? 0) : m.agents;
    return `<li><span class="v">${esc(m.name)}</span><span class="lv ${level}">${esc(word)}</span>${n == null ? '' : `<span class="num">${count(n, 'agent')}</span>`}</li>`;
  }).join('');
  return `<section>${head('RUNNING', `${running} running`)}${lines ? `<ul class="col-machines">${lines}</ul>` : ''}</section>`
    + (S.costs ? allowanceMini(null, S.costs) : '');
}

// Patches only the column, so a live row change never redraws the whole list.
let colDrawn = '';
function patchColumn(project) {
  const aside = document.querySelector('#view .col-side');
  if (!aside) return;
  const html = columnHtml(project);
  if (html === colDrawn) return;
  colDrawn = html;
  aside.innerHTML = html;
}

function patch(foldChanged = false) {
  const root = page();
  if (!root) return;
  const project = root.dataset.agents;
  patchColumn(project);
  const grouped = groups(project);
  const { current, lists: shown, ended } = grouped;
  setPart(root, 'toolbar', toolbar(current));
  const box = root.querySelector('[data-part="lists"]');
  const wanted = shown.map((g) => g.key);
  if (ended.length) wanted.push('ended');
  const sections = [...box.querySelectorAll('[data-group]')];
  const same = wanted.length && wanted.join('\n') === sections.map((el) => el.dataset.group).join('\n')
    && (!ended.length || Boolean(sections.at(-1).querySelector('ul')) === S.finished);
  if (foldChanged || !same) {
    setPart(root, 'lists', lists(project, grouped));
    // the lists are patched from here on, so what was set no longer says what is shown
    partsDrawn.delete(box);
    return;
  }
  const held = box.contains(document.activeElement) ? document.activeElement.dataset : null;
  shown.forEach((g, i) => {
    setPart(sections[i], 'group', groupHead(g));
    patchList(sections[i].querySelector('ul'), ordered(g.list));
  });
  if (ended.length) {
    const fold = sections.at(-1);
    const button = fold.querySelector('[data-act="finished"]');
    if (button.textContent !== foldText(ended.length)) button.textContent = foldText(ended.length);
    if (S.finished) patchList(fold.querySelector('ul'), ordered(ended));
  }
  if (held && !box.contains(document.activeElement)) restoreFocus(box, held);
}

// the page counts the minutes itself, so the server sends no row for a clock
function tick() {
  for (const el of document.querySelectorAll('[data-since]')) {
    const text = timeText(el.dataset, el.dataset.bare === '1');
    if (el.textContent !== text) el.textContent = text;
  }
}
let ticking = 0;

// ---------- the drawer ----------

const stepRow = (state, text) => {
  const [mark, word] = { done: ['✓', 'done'], now: ['●', 'now'], todo: ['○', 'to do'] }[state];
  return `<li class="${state === 'now' ? 'now' : state === 'done' ? 'is-done' : ''}"><span class="mk" aria-hidden="true">${mark}</span><span>${esc(text)}<span class="vh"> (${word})</span></span></li>`;
};

function stepsPart(one) {
  const cut = S.all ? 0 : Math.max(0, one.steps.length - STEPS_SHOWN);
  const steps = one.steps.slice(cut).map((s) => stepRow(s.state, s.text)).join('');
  const why = one.problem ? `<p class="bad">${esc(one.problem)}</p>` : '<p class="sub">It has not reported a step yet.</p>';
  return `${head('WHAT IT HAS DONE')}${cut ? `<button class="link" data-act="allsteps">Show the ${cut} before these</button>` : ''}
    ${steps ? `<ul class="steps">${steps}</ul>` : why}`;
}

const helpersPart = (one) => (one.helpers.length ? `${head('ITS HELPERS', String(one.helpers.length))}<ul class="steps">${one.helpers.map((h) =>
  `<li>${stateMark(h.state)}<span><button class="link" data-act="agent" data-n="${esc(h.id)}">${esc(h.job)}</button> <span class="sub">${esc(h.name)}</span></span></li>`).join('')}</ul>` : '');

function wordsPart(one) {
  const said = one.said && !one.result ? `${head('LAST WORDS')}<p class="told" style="white-space:pre-wrap">${withCode(one.said)}</p>` : '';
  const result = one.result ? `${head('RESULT')}<p class="told" style="white-space:pre-wrap">${withCode(one.result)}</p>` : '';
  return said + result;
}

const toldPart = (a) => `${(S.told[a.id] ?? []).map((t) => `<p class="told"><b>you</b> ${esc(t)} <span class="sub">· delivered</span></p>`).join('')}
  ${S.note[a.id] ? `<p class="sub">${esc(S.note[a.id])}</p>` : ''}`;

function buttonsPart(ctx, a) {
  const chat = projectOf(a.project) ? `<a class="btn" href="#project/${esc(a.project)}/chat">Project chat</a>` : '';
  const off = ctx?.down ? ' disabled' : '';
  if (S.asking === a.id && !over(a)) {
    return `<p>Stop ${esc(a.name)}?${a.helpers ? ' Its helpers stop too.' : ''}</p><p class="row-btns">
      <button class="btn primary" data-act="stop" data-n="${esc(a.id)}"${off}>Yes, stop it</button><button class="btn" data-act="keep">Keep it going</button></p>`;
  }
  return `<p class="row-btns"><button class="btn" data-act="halt" data-n="${esc(a.id)}"${over(a) ? ' disabled' : off}>Stop it</button>${chat}</p>`;
}

function factsPart(one) {
  const d = one.details;
  const at = (ms) => (ms ? new Date(ms).toLocaleString('en-NZ', { dateStyle: 'medium', timeStyle: 'short' }) : null);
  const facts = [['Name', one.agent.name], ['Role', d.role], ['Runbook', d.runbook], ['Model', d.model], ['Thinking', d.thinking],
    ['Cost', d.costMicros == null ? null : money(d.costMicros / 1e6)], ['Tokens', d.tokens == null ? null : tokens(d.tokens)],
    ['Machine', d.machine === 'local' ? 'this Mac' : d.machine], ['Started', at(d.started)], ['Ended', at(d.ended)],
    ['Lane', d.id], ['Branch', d.branch], ['Commit', d.commit]];
  return `<button class="link" data-act="drawermore" aria-expanded="${S.more}">${S.more ? 'Hide details' : 'Details'}</button>
    ${S.more ? `<dl class="facts">${facts.filter(([, v]) => v).map(([k, v]) => `<dt>${k}</dt><dd>${esc(v)}</dd>`).join('')}</dl>` : ''}`;
}

function againPart(one) {
  const { agent, attempts } = one;
  if (agent.state !== 'failed' && agent.state !== 'stopped') return '';
  if (attempts?.state === 'unclear') return `<p class="again sub">Can't tell if it was started again</p>`;
  if (attempts?.state === 'never') return '<p class="again sub">Not started again</p>';
  if (attempts?.state !== 'started' || !attempts.latest) return '';
  const latest = attempts.lanes?.find((lane) => lane.id === attempts.latest);
  if (!latest) return '';
  return `<p class="again">Started again as <a href="#agents/${esc(encodeURIComponent(latest.id))}">${esc(latest.name)}</a>, ${esc(latest.state)}, ${ago(latest.since)}</p>`;
}

function topPart(one) {
  const a = one.agent;
  const when = time({ ...a, started: a.started ?? one.details.started }, true);
  return `<h2 class="v">${esc(a.job)}</h2><p>${stateMark(a.state)} <span class="sub">${when}</span></p>
    <p class="${a.state === 'failed' ? 'bad' : ''}">${esc(a.doing)}</p>`;
}

function attemptsPart(one) {
  const lanes = one.attempts?.lanes ?? [];
  if (lanes.length < 2) return '';
  const rows = lanes.map((lane) => {
    const me = lane.id === one.agent.id;
    return `<li><a class="att${me ? ' me' : ''}" href="#agents/${esc(encodeURIComponent(lane.id))}"${me ? ' aria-current="true"' : ''}>
      ${stateMark(lane.state)}<span class="v">${esc(lane.name)}</span><span class="sub">${esc(lane.doing)}</span></a></li>`;
  }).join('');
  return `${head('ATTEMPTS', String(lanes.length))}<ul class="attempts">${rows}</ul>`;
}

function requestPart(one) {
  if (!one.request?.text) return '';
  const { text, link } = one.request;
  return `<p class="req"><span class="sub">Request</span> ${link ? `<a href="${esc(link)}">${esc(text)}</a>` : esc(text)}</p>`;
}

const PARTS = [['again', (ctx, one) => againPart(one)], ['top', (ctx, one) => topPart(one)],
  ['attempts', (ctx, one) => attemptsPart(one)], ['request', (ctx, one) => requestPart(one)],
  ['steps', (ctx, one) => stepsPart(one)], ['helpers', (ctx, one) => helpersPart(one)],
  ['words', (ctx, one) => wordsPart(one)], ['told', (ctx, one) => toldPart(one.agent)]];
const AFTER = [['buttons', (ctx, one) => buttonsPart(ctx, one.agent)], ['facts', (ctx, one) => factsPart(one)]];

export function drawer(ctx, one) {
  if (!one) return '';
  const a = one.agent;
  const box = document.getElementById(`tell-${a.id}`);
  const part = ([name, make]) => {
    const html = make(ctx, one);
    return `<div data-part="${name}"${html ? '' : ' hidden'}>${html}</div>`;
  };
  const off = over(a) || ctx?.down ? ' disabled' : '';
  return `<aside class="drawer" aria-label="One agent" data-agent="${esc(a.id)}" style="--p:${colour(a.project)}">
    <div class="drawer-h">${projectLink(a.project)}<button class="btn" data-act="agent" data-n="${esc(a.id)}">Close</button></div>
    ${PARTS.map(part).join('')}
    <form class="reply" data-form="tell" data-n="${esc(a.id)}"><label class="vh" for="tell-${esc(a.id)}">Tell it something</label>
      <input id="tell-${esc(a.id)}" name="text" data-draft="tell-${esc(a.id)}" value="${esc(box?.value ?? '')}" placeholder="${over(a) ? 'It has ended' : 'Tell it something'}" autocomplete="off"${off}><button class="btn"${off}>Send</button></form>
    ${AFTER.map(part).join('')}</aside>`;
}

const withDrawer = (inner, ctx) => {
  const one = S.one?.agent.id === S.open ? S.one : null;
  return `<div class="split${one ? ' open' : ''}"><div class="split-main">${inner}</div>${drawer(ctx, one)}</div>`;
};

function patchDrawer(ctx) {
  const split = page()?.closest('.split');
  if (!split) return;
  const one = S.one?.agent.id === S.open ? S.one : null;
  const shown = split.querySelector('.drawer');
  split.classList.toggle('open', Boolean(one));
  if (!one) return void shown?.remove();
  if (shown?.dataset.agent !== one.agent.id) {
    shown?.remove();
    split.insertAdjacentHTML('beforeend', drawer(ctx, one));
    return;
  }
  for (const [name, html] of [...PARTS, ...AFTER]) setPart(shown, name, html(ctx, one));
  const off = over(one.agent) || Boolean(ctx.down);
  for (const el of shown.querySelectorAll('.reply input, .reply button')) if (el.disabled !== off) el.disabled = off;
}

// Reads the open agent again. While one read runs, more changes wait for a single read after it.
let reading = false;
let again = false;
async function readOpen(ctx) {
  if (reading) { again = true; return; }
  reading = true;
  try {
    do {
      again = false;
      const id = S.open;
      if (!id) break;
      const one = await ctx.get('agents', { id });
      if (S.open === id) {
        S.one = one;
        patchDrawer(ctx);
      }
    } while (again || (S.open && S.one?.agent.id !== S.open));
  } finally {
    reading = false;
  }
}

// A row switch replaces the address without changing the router's cached ctx.id.
function addressNames(id) {
  const part = location.hash.split('?')[0].split('/').pop() ?? '';
  try {
    return decodeURIComponent(part) === id;
  } catch {
    return part === id;
  }
}

async function open(ctx, id) {
  Object.assign(S, { open: id, asking: null, more: false, all: false });
  const base = ctx.project ? `#project/${encodeURIComponent(ctx.project)}/agents` : '#agents';
  const hash = id ? `${base}/${encodeURIComponent(id)}` : base;
  if (location.hash !== hash) history.replaceState(null, '', hash);
  patch();
  patchDrawer(ctx);
  if (!id) return;
  try {
    await readOpen(ctx);
  } catch (error) {
    toast(error.message);
    if (S.open !== id) return;
    S.open = null;
    patch();
    patchDrawer(ctx);
  }
}

export default {
  name: 'agents',
  async load(ctx) {
    if (ctx.id && ctx.id !== S.open && addressNames(ctx.id)) S.open = ctx.id;
    const [data, machines, costs] = await Promise.all([
      ctx.get('agents', ctx.project ? { project: ctx.project } : {}),
      ctx.get('machines').catch(() => null),
      ctx.get('costs').catch(() => null),
    ]);
    S.machines = machines?.rows ?? null;
    S.costs = costs ?? null;
    if (S.open) {
      // an agent that has left the list leaves only its drawer empty, not the page
      S.one = await ctx.get('agents', { id: S.open }).catch((error) => { toast(error.message); return null; });
      if (!S.one) S.open = null;
    }
    return data;
  },
  view(ctx, data) {
    if (!data) return '<p class="sub">Loading…</p>';
    // the frame draws again from what was first loaded; the rows that came since are newer
    take(data);
    S.down = Boolean(ctx.down);
    partsDrawn = new WeakMap();
    ticking ||= setInterval(tick, 10000);
    return ctx.project ? agentsTab(ctx, ctx.project) : agentsScreen(ctx);
  },
  // the frame puts this in the wide window's right column; a page with nothing to say returns ''
  column(ctx, data) {
    take(data);
    if (!S.data) return '';
    S.down = Boolean(ctx?.down);
    colDrawn = columnHtml(ctx?.project ?? '');
    return colDrawn;
  },
  rows(ctx, set, gone) {
    const changed = Object.entries(set);
    for (const id of gone) S.agents.delete(id);
    for (const [id, a] of changed) S.agents.set(id, a);
    patch();
    if (!S.open) return;
    const shown = new Set([S.open]);
    if (S.one?.agent.id === S.open) {
      for (const lane of S.one.attempts?.lanes ?? []) shown.add(lane.id);
    }
    const touched = gone.some((id) => shown.has(id)) || changed.some(([id, a]) => shown.has(id) || a.parent === S.open);
    // the next change reads it again, so a failed read here needs no message of its own
    if (touched) readOpen(ctx).catch(() => {});
  },
  act: {
    agent: (el, ctx) => open(ctx, S.open === el.dataset.n ? null : el.dataset.n),
    fold(el) {
      const id = el.dataset.n;
      if (!S.opened.delete(id)) S.opened.add(id);
      try { sessionStorage.setItem(OPEN_KEY, JSON.stringify([...S.opened])); } catch { /* Keep the in-memory folds. */ }
      el.focus({ preventScroll: true });
      patch(true);
    },
    filter(el) { S.filter = el.dataset.v; patch(); },
    detail() { S.detail = !S.detail; patch(); },
    finished() { S.finished = !S.finished; patch(); },
    drawermore(el, ctx) { S.more = !S.more; patchDrawer(ctx); },
    allsteps(el, ctx) { S.all = true; patchDrawer(ctx); },
    halt(el, ctx) { S.asking = el.dataset.n; patchDrawer(ctx); },
    keep(el, ctx) { S.asking = null; patchDrawer(ctx); },
    async stop(el, ctx) {
      const id = el.dataset.n;
      el.disabled = true;
      const reply = await ctx.send('stop', { id });
      el.disabled = false;
      if (!reply) return;
      S.asking = null;
      S.note[id] = reply.said;
      patchDrawer(ctx);
      await readOpen(ctx).catch((error) => toast(error.message));
    },
  },
  submit: {
    async tell(form, ctx) {
      const id = form.dataset.n;
      const box = form.elements.text;
      const text = box.value.trim();
      if (!text) return;
      const reply = await ctx.send('tell', { id, text });
      if (!reply) return;
      (S.told[id] ??= []).push(text);
      if (box.value.trim() === text) {
        box.value = '';
        // the frame keeps drafts by watching for typing
        box.dispatchEvent(new Event('input', { bubbles: true }));
      }
      patchDrawer(ctx);
    },
  },
  keys: {},
};

// The portal frame: routes, the top bar, the project head, live changes, keys. Tabs plug in through TABS.
import home, { projectColumn } from './home.js';
import posts from './posts.js';
import contributions from './contributions.js';
import thread from './thread.js';
import plan from './plan.js';
import chat from './chat.js';
import agents from './agents.js';
import costs from './costs.js';
import hillclimb, { stop as stopHillclimb } from './hillclimb.js';
import runbooks from './runbooks.js';
import setup from './setup.js';
import research from './research.js';
import calls from './calls.js';
import votes from './votes.js';
import machines from './machines.js';
import models from './models.js';
import settings from './settings.js';
import phone from './phone.js';
import searchTab, * as search from './search.js';
import projectList, { visit, rail, foldRail, foldSection, keepOpened } from './side.js';
import { esc, colour, money, toast, showImage, copy, setProjects, openSheet, closeOverlay, filterToast } from './lib.js';

const TABS = { home, projects: projectList, contributions, posts, thread, plan, chat, agents, costs, runbooks, setup, research, hillclimb };
// Every module: a data-act, data-form or data-input the open tab does not have is looked for in these.
const MODULES = [home, contributions, posts, thread, plan, chat, agents, costs, runbooks, setup, research, calls, votes, machines, models, settings, phone, searchTab];
const PROJECT_TABS = ['posts', 'research', 'plan', 'chat', 'agents', 'runbooks', 'hillclimb'];
const TAB_LABEL = { contributions: 'Pull requests', 'contributions/prepared': 'Prepared', 'contributions/merged': 'Merged', 'contributions/next': 'Next issue',
  posts: 'Posts', research: 'Research', plan: 'Plan', chat: 'Chat', agents: 'Agents', runbooks: 'Runbooks', hillclimb: 'Hillclimb' };
const CONTRIBUTION_TABS = ['contributions', 'contributions/prepared', 'contributions/merged', 'contributions/next'];
const projectInfo = (key) => state.projects.find((p) => p.key === key);
// Hillclimb is a tab only where the project has a ledger: the project's lines name one (/api/projects, home.rs).
const hasLedger = (key) => state.lines[key]?.hillclimb != null;
const tabsOf = (key) => PROJECT_TABS.filter((tab) => tab !== 'hillclimb' || hasLedger(key));
const isContributions = (p) => p?.kind === 'contributions';
const projectTab = (tab, id) => tab === 'contributions' && CONTRIBUTION_TABS.includes(`${tab}/${id}`) ? `${tab}/${id}` : tab;
const THEME_KEY = 'frankPortalTheme';
const KEYS = [['1 – 5', 'Home, Projects, Chat, Agents, Costs'], ['6', 'Machine and settings'], ['[ ]', 'the project’s previous or next tab'],
  ['/ or ⌘K', 'open anything'], ['j / k', 'next or previous question'], ['a b c', 'answer the marked question'], ['r', 'reply in words'],
  ['u', 'undo the last answer'], ['t', 'light or dark'], ['Esc', 'close']];
const SLOW_MS = 3000; // a load still waiting after this long is drawn as slow
const LOADING = 'Loading…';
const SLOW = 'Frank is taking a while to answer…';
const DOWN = 'Frank is not running or is restarting.';
const DOWN_BANNER = `${DOWN} Start it on the Mac if it is stopped; this page will update when it is back.`;
const NO_LINK = 'No connection to the Mac.';
const OFFLINE_MS = 5000; // a lost connection must last this long before the bar, the toast and disabled answers show

const state = {
  projects: [], lines: {}, told: {}, column: {}, open: 0, pending: new Set(), down: false, offline: false, lost: false, theme: 'dark',
  lastProject: '', lastChat: '',
};
const cache = new Map(); // address of a page -> the data its tab last loaded
const spots = new Map(); // address -> scroll position when we left it
const DRAFTS_KEY = 'frankPortalDrafts';
// The drafts a 401 reload kept (see request), read once and forgotten.
function takeDrafts() {
  try {
    const saved = sessionStorage.getItem(DRAFTS_KEY);
    sessionStorage.removeItem(DRAFTS_KEY);
    return saved ? Object.entries(JSON.parse(saved)) : [];
  } catch {
    return []; // storage is off: nothing was kept
  }
}
const drafts = new Map(takeDrafts()); // data-draft key -> the text he typed, kept across tab changes
const errors = new Map(); // address -> the message of a first load that failed
let cur = null; // the route on screen
let lastAddr = null;
let es = null;
let shown = '';
let seq = 0;
let slow = false;
let slowTimer = null;
let offlineTimer = null;
let projectTimer, contributionTimer;
let projectPolls = 0;

const $ = (s) => document.querySelector(s);
// A lost-connection toast waits until the loss has lasted OFFLINE_MS (see setOffline).
filterToast((text) => text !== NO_LINK || state.lost);
const unpct = (s) => { try { return decodeURIComponent(s); } catch { return s; } };

// The route from the hash: kind says which page, tab says which module draws it.
function parse(hash) {
  const [path, query = ''] = hash.slice(1).split('?');
  const [first, a = '', b = '', c = ''] = path.split('/').map(unpct);
  let r;
  // the third part after a project's tab names one runbook; after setup, one setting
  if (first === 'project' && a) {
    const contribution = isContributions(projectInfo(a)) && (!b || b === 'contributions');
    r = { kind: 'project', tab: contribution ? 'contributions' : PROJECT_TABS.includes(b) ? b : 'posts', project: a, id: c };
    // A shared contributions address opened before the project is classified keeps polling until it is.
    if (!contribution && b === 'contributions') r.wanted = true;
  } else if (first === 'projects') r = { kind: 'projects', tab: 'projects' };
  else if (first === 'chat') r = { kind: 'chat', tab: 'chat', project: a || 'main' };
  else if (first === 'post' && a) r = { kind: 'post', tab: 'thread', id: a };
  else if (first === 'research') r = a ? { kind: 'research', tab: 'research', id: a } : { kind: 'research', tab: 'research', project: '' };
  // a Markdown file of a notes folder, by its absolute path (unpct above decodes it, raw when malformed)
  else if (first === 'read' && a) r = { kind: 'read', tab: 'research', path: a };
  else if (first === 'agents') r = { kind: 'agents', tab: 'agents', id: a };
  else if (first === 'costs') r = { kind: 'costs', tab: 'costs' };
  else if (first === 'setup' || first === 'devices') r = { kind: 'setup', tab: 'setup', id: a };
  else r = { kind: 'home', tab: 'home' };
  // A late classification must never reuse the Posts payload for a contributions view.
  r.addr = r.kind === 'project' && (!b || b === 'contributions') ? `project/${encodeURIComponent(a)}/${r.tab}${c ? '/' + encodeURIComponent(c) : ''}` : path || 'home';
  r.query = new URLSearchParams(query);
  return r;
}

// A request to Frank. A network failure says there is no connection; a 401 reloads so the sign-in shows.
async function request(url, init) {
  let res;
  try {
    res = await fetch(url, init);
  } catch (e) {
    if (e?.name === 'AbortError' || init?.signal?.aborted) throw e;
    setOffline(true);
    throw new Error(NO_LINK);
  }
  setOffline(false);
  if (res.status === 401) {
    keepDrafts();
    location.reload();
    throw new Error('Sign in again.');
  }
  const body = await res.json().catch(() => ({}));
  if (!res.ok) {
    const e = new Error(body.error ?? 'Frank could not answer.');
    e.status = res.status;
    throw e;
  }
  return body;
}

// Keeps what he typed for the reload a 401 brings, so a refused sign-in loses no draft.
function keepDrafts() {
  try {
    sessionStorage.setItem(DRAFTS_KEY, JSON.stringify(Object.fromEntries(drafts)));
  } catch {
    // storage is off: the drafts are lost, as before
  }
}

// What a tab asks the server for: GET /api/<name>, with its params as the query.
async function fetchTab(name, params = {}, init = {}) {
  const qs = new URLSearchParams(params).toString();
  return request(`/api/${name}${qs ? '?' + qs : ''}`, init);
}

// One action: POST /api/do. A refused action shows its sentence and gives null, so the page keeps what was typed.
async function send(action, body = {}) {
  let answer;
  try {
    answer = await request('/api/do', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ ...body, do: action }) });
  } catch (e) {
    toast(e.message);
    return null;
  }
  if (!answer.ok) {
    toast(answer.error ?? 'Frank could not do that.');
    return null;
  }
  return answer;
}

// The context a tab's functions get. Built fresh for each call, so project and data are current.
function ctx() {
  const r = cur;
  const data = cache.get(r.addr);
  return {
    project: r.project || data?.project || '',
    id: r.id ?? '',
    path: r.path ?? '',
    query: r.query,
    data,
    get: (name, params, init) => fetchTab(name, params, init),
    send,
    go: (hash) => { location.hash = hash; },
    reload,
    redraw: () => {
      if (data !== undefined) cache.set(r.addr, data);
      paint();
    },
    patch: (rows, gone = []) => {
      if (!Array.isArray(data?.rows)) return reload();
      keepRows(data, Object.fromEntries(rows.map((x) => [x.id, x])), gone);
      if (!patchDom(rows.map((x) => x.id), data.rows, gone)) reload();
    },
    get down() { return state.down || state.lost; },
  };
}

// The names a page asks /api/events for: the tab's show (a name or a list), or its own name.
function showList() {
  const mod = TABS[cur.tab];
  const names = mod.show ? mod.show(ctx()) : mod.name;
  return Array.isArray(names) ? names : [names];
}

// Live changes: one EventSource for the tabs on screen. It stays closed while the page is hidden.
function connect() {
  const names = showList().join(',');
  if (es && names === shown) return;
  if (es) es.close();
  es = null;
  shown = names;
  if (document.hidden) return;
  const source = new EventSource(`/api/events?show=${encodeURIComponent(names)}`);
  source.addEventListener('rows', (e) => { setOffline(false); rowsEvent(JSON.parse(e.data)); });
  source.addEventListener('touch', (e) => { setOffline(false); touchEvent(JSON.parse(e.data).tab); });
  source.addEventListener('down', () => setDown(true));
  source.addEventListener('up', () => { setOffline(false); if (state.down) retry(); });
  source.addEventListener('theme', (e) => applyTheme(e.data));
  // an error is no connection, also while the browser retries; an open stream brings the page up to date
  source.onopen = () => {
    if (!state.offline && !state.down) return;
    retry();
  };
  source.onerror = () => {
    setOffline(true);
    if (source.readyState === EventSource.CLOSED) reopen(source);
  };
  es = source;
}

// The browser gave up on the stream: look at the reply once (a 401 reloads), then open it again after a second.
async function reopen(source) {
  if (es === source) es = null;
  try {
    const res = await fetch(`/api/events?show=${encodeURIComponent(shown)}`, { cache: 'no-store' });
    await res.body?.cancel();
    if (res.status === 401) {
      keepDrafts();
      return location.reload();
    }
    setOffline(false);
  } catch {
    setOffline(true);
  }
  setTimeout(connect, 1000);
}

function rowsEvent({ tab, set = {}, gone = [] }) {
  if (!cur) return;
  const mod = TABS[cur.tab];
  // the shown name whose part before the colon is the event's tab
  const name = showList().find((n) => n.split(':')[0] === tab);
  if (name === undefined) {
    if (mod.also?.includes(tab)) reload();
    return;
  }
  refreshLine();
  // a name with a colon (chat:<key>) takes only its own project's rows
  const own = name.includes(':') ? `${name.slice(name.indexOf(':') + 1)}/` : '';
  const mine = Object.fromEntries(Object.entries(set).filter(([id]) => id.startsWith(own)));
  const goneMine = gone.filter((id) => id.startsWith(own));
  const data = cache.get(cur.addr);
  if (Array.isArray(data?.rows)) keepRows(data, mine, goneMine);
  if (mod.rows) return mod.rows(ctx(), mine, goneMine);
  if (!Array.isArray(data?.rows) || !patchDom(Object.keys(mine), data.rows, goneMine)) load();
}

function touchEvent(tab) {
  if (!cur) return;
  const mod = TABS[cur.tab];
  if (tab === 'calls') fetchProjects();
  if (showList().some((n) => n.split(':')[0] === tab) || mod.also?.includes(tab)) reload();
  else if (tab === 'calls') refreshLine();
}

// Applies rows to ctx.data, so a later load and a patch agree.
function keepRows(data, set, gone) {
  data.rows = data.rows.filter((x) => !gone.includes(x.id));
  for (const [id, row] of Object.entries(set)) {
    const r = { ...row, id };
    const at = data.rows.findIndex((x) => x.id === id);
    if (at >= 0) data.rows[at] = r;
    else data.rows.push(r);
  }
}

// Replaces only the rows that changed, in place; a new row goes where the list puts it. False when the page has no row to put it beside.
function patchDom(changed, list, gone) {
  const view = document.getElementById('view');
  const mod = TABS[cur.tab];
  const els = new Map([...view.querySelectorAll('[data-row]')].map((el) => [el.dataset.row, el]));
  for (const id of gone) {
    els.get(id)?.remove();
    els.delete(id);
  }
  const byId = new Map(list.map((x) => [x.id, x]));
  for (const id of changed) {
    const node = fragment(mod.row(ctx(), byId.get(id)));
    const old = els.get(id);
    if (old) {
      old.replaceWith(node);
    } else {
      const at = list.findIndex((x) => x.id === id);
      const next = list.slice(at + 1).map((x) => els.get(x.id)).find(Boolean);
      const prev = list.slice(0, at).reverse().map((x) => els.get(x.id)).find(Boolean);
      if (next) next.before(node);
      else if (prev) prev.after(node);
      else return false;
    }
    els.set(id, node);
  }
  return true;
}

function fragment(html) {
  const tpl = document.createElement('template');
  tpl.innerHTML = html.trim();
  return tpl.content.firstElementChild;
}

// Loads the tab's data, keeps it for this address and draws it. A load that is overtaken by a newer one is dropped.
// While Frank is stopped or restarting the page waits for it to be back and reloads on its own then.
async function load() {
  const r = cur;
  const mod = TABS[r.tab];
  if (!mod.load) return;
  clearTimeout(contributionTimer);
  const mine = ++seq;
  slow = false;
  clearTimeout(slowTimer);
  if (state.down) {
    paint();
    return;
  }
  slowTimer = setTimeout(() => {
    if (mine !== seq || cur?.addr !== r.addr || state.down) return;
    slow = true;
    paint();
  }, SLOW_MS);
  try {
    const data = await mod.load(ctx());
    if (mine !== seq || cur.addr !== r.addr) return;
    clearTimeout(slowTimer);
    slow = false;
    cache.set(r.addr, data);
    errors.delete(r.addr);
    // a post or a piece of research he has open goes under RECENT in the left bar
    const title = r.kind === 'post' ? data.post?.title ?? data.call?.title : ((r.kind === 'research' && r.id) || r.kind === 'read') ? data.piece?.title : '';
    if (title) keepOpened(r.addr, title);
    paint();
  } catch (e) {
    if (mine !== seq || cur.addr !== r.addr) return;
    clearTimeout(slowTimer);
    slow = false;
    if (state.down) return;
    // A brief lost connection shows only the live mark: no toast and no error line until OFFLINE_MS pass.
    if (e.message === NO_LINK && !state.lost) {
      paint();
      return;
    }
    // The server answered and refused this address: what was cached for it is no longer true there.
    if (e.status === 404) cache.delete(r.addr);
    // The same refusal on a retry is already on screen; saying it again would only restart its timer.
    if (errors.get(r.addr) !== e.message) toast(e.message);
    if (!cache.has(r.addr)) {
      errors.set(r.addr, e.message);
      paint();
    }
  } finally {
    if (cur === r && mine === seq && mod === contributions && !document.hidden) {
      const data = cache.get(r.addr);
      const checking = !data || data.checking || ['checking', 'unknown'].includes(data.state);
      // A refused address is tried again slowly, so a shared link to a PR the next refresh adds still opens.
      const wait = errors.has(r.addr) ? 15000 : checking ? 2000 : 15000;
      contributionTimer = setTimeout(load, wait);
    }
  }
}

// The page's project key, for the head line: '' when the page has no head.
const headKey = (r) => (['project', 'post', 'research'].includes(r.kind) ? r.project || cache.get(r.addr)?.project || '' : '');

// A reload refetches the head line too, since the tab's summary may have moved.
function refreshLine() {
  if (state.down) return;
  const key = headKey(cur);
  if (key) fetchLines(key, true);
}

function reload() {
  refreshLine();
  load();
}

// The right column: the one place a page fills. A tab module exports `column(ctx, data)` returning what goes in
// it (Home: Try this and the allowance; a project tab such as Plan or Chat fills its own), or '' when it has nothing
// to show there. A project page whose own column is '', or that has none of its own, gets home.js's projectColumn (a
// line about it, running now, next step, n of m done, its Try this and a button to its chat). Only a page with
// neither gets no column, and the middle takes the room.
function pageColumn(r, ctx, data) {
  const own = TABS[r.tab].column?.(ctx, data);
  if (own) return own;
  if (r.kind === 'project') {
    const info = state.column[r.project];
    return info ? projectColumn(r.project, state.projects.find((p) => p.key === r.project), info) : '';
  }
  return '';
}

// The tab's frame and page, drawn from the last data for this address, and the top bar.
function paint() {
  const r = cur;
  const data = cache.get(r.addr);
  const mod = TABS[r.tab];
  const project = r.project || data?.project || '';
  const headed = ['project', 'post', 'research'].includes(r.kind) && project && !(r.kind === 'research' && r.id);
  const headTab = r.kind === 'project' ? r.tab : r.kind === 'post' ? 'posts' : 'research';
  if (headed && !state.lines[project] && !state.down) fetchLines(project);
  const p = projectInfo(project);
  const head = headed ? projHead(project, projectTab(headTab, r.id), p) : '';
  // the tab's content takes the project's colour too (the plan bar, a runbook's edge, the drawer)
  const view = document.getElementById('view');
  if (headed) view.style.setProperty('--p', colour(p));
  else view.style.removeProperty('--p');
  // the body waits for the tab's first data; a stopped daemon, a first load that failed,
  // or a load still waiting each says so in a quiet line
  const ready = data !== undefined || !mod.load;
  const c = ctx();
  const column = ready && !state.down ? pageColumn(r, c, data) : '';
  c.column = column; // Home draws its column inside .home, so on a phone it sits above the feed
  const waiting = slow ? SLOW : LOADING;
  const body = state.down ? `<p class="sub" role="status">${esc(DOWN)}</p>`
    : ready ? mod.view(c, data)
      : errors.has(r.addr) ? `<p class="sub">${esc(errors.get(r.addr))}</p>`
        : state.lost ? `<p class="sub" role="status">${esc(NO_LINK)}</p>`
          : `<p class="sub" role="status">${esc(waiting)}</p>`;
  const fresh = r.addr !== lastAddr;
  const aside = column && r.kind !== 'home'
    ? `<aside class="col-side"${r.kind === 'project' ? ` id="pcol" aria-label="About ${esc(p?.name ?? project)}" style="--p:${esc(colour(p))}"` : ' aria-label="Side column"'}>${column}</aside>`
    : '';
  paintView(head + body + aside, fresh, fresh && ready);
  // an address that names a row (a runbook, a setting) brings that row into sight on its first drawing
  if (fresh && ready) document.querySelector('#view [data-here]')?.scrollIntoView({ block: 'center' });
  if (ready) lastAddr = r.addr;
  chrome();
  $('#banner').innerHTML = banner();
}

// Swaps the page for html without touching what did not change: typed text, focus and scroll stay.
// restore: the first drawing with data of a page, where its scroll comes back.
function paintView(html, fresh, restore) {
  const view = document.getElementById('view');
  const logs = [...view.querySelectorAll('[data-log]')].map((el) => el.scrollHeight - el.scrollTop - el.clientHeight < 8);
  const tpl = document.createElement('template');
  tpl.innerHTML = html;
  tpl.content.querySelectorAll('[data-draft]').forEach((el) => { if (drafts.has(el.dataset.draft)) el.value = drafts.get(el.dataset.draft); });
  sync(view, tpl.content);
  // a chat log sticks to its bottom only if it was there
  view.querySelectorAll('[data-log]').forEach((el, i) => { if (fresh || logs[i] !== false) el.scrollTop = el.scrollHeight; });
  if (restore) window.scrollTo(0, spots.get(cur.addr) ?? 0);
  keepInView('.ptabs', '[aria-selected="true"]');
  keepInView('.chips', '[aria-current="true"]');
}

// Brings the current item of a row that scrolls sideways into sight, as the mock-up does.
function keepInView(bar, on) {
  const el = $(bar);
  const cell = el?.querySelector(on);
  if (!cell) return;
  const left = cell.offsetLeft;
  const right = left + cell.offsetWidth;
  if (left < el.scrollLeft || right > el.scrollLeft + el.clientWidth) el.scrollLeft = left - (el.clientWidth - cell.offsetWidth) / 2;
}

// Makes the live children of parent match next, by data-row or id where there is one, else by position and tag.
function sync(parent, next) {
  const old = [...parent.childNodes];
  const incoming = [...next.childNodes];
  const byKey = new Map();
  for (const o of old) {
    const k = keyOf(o);
    if (k) byKey.set(k, o);
  }
  // Gone keyed nodes leave first, so a node that stays (a box he is typing in) is never moved and loses its focus.
  const keys = new Set(incoming.map(keyOf));
  for (const [k, o] of byKey) if (!keys.has(k)) o.remove();
  const taken = new Set();
  let slot = parent.firstChild;
  incoming.forEach((n, i) => {
    const k = keyOf(n);
    let node = k ? byKey.get(k) : old[i];
    if (node && (taken.has(node) || keyOf(node) !== k || node.nodeName !== n.nodeName)) node = null;
    if (node) {
      taken.add(node);
      morph(node, n);
      if (node === slot) slot = slot.nextSibling;
      else parent.insertBefore(node, slot);
    } else {
      parent.insertBefore(n, slot);
    }
  });
  for (const o of old) if (!taken.has(o)) o.remove();
}

function keyOf(node) {
  if (node.nodeType !== 1) return '';
  if (node.dataset.row !== undefined) return `r:${node.dataset.row}`;
  return node.id ? `i:${node.id}` : '';
}

const FIELD = /^(INPUT|TEXTAREA|SELECT)$/;

// Brings one live node in line with its new copy. A box being typed in keeps its value and focus.
function morph(a, b) {
  if (a.nodeType !== 1) {
    if (a.nodeValue !== b.nodeValue) a.nodeValue = b.nodeValue;
    return;
  }
  const field = FIELD.test(a.nodeName);
  for (const { name, value } of [...b.attributes]) {
    if (!(field && name === 'value') && a.getAttribute(name) !== value) a.setAttribute(name, value);
  }
  for (const { name } of [...a.attributes]) {
    if (!b.hasAttribute(name) && !(field && name === 'value')) a.removeAttribute(name);
  }
  if (field && a !== document.activeElement && a.value !== b.value) a.value = b.value;
  sync(a, b);
}

// What the project is doing, in a line or two above its tabs: running, done today, and what comes next.
function told(key, p) {
  const line = state.told[key];
  if (!line) return '';
  const run = p?.parked ? 'parked' : p?.running ? `● ${p.running} running` : 'idle';
  const done = line.doneToday ? ` · done today: ${esc(line.doneToday)}` : '';
  const nano = (v) => (v == null ? '–' : money(v / 1e9));
  const cost = line.paidTodayNano != null || line.listTodayNano != null || line.paidWeekNano != null || line.listWeekNano != null
    ? `<p class="proj-cost">paid today ${nano(line.paidTodayNano)} · this week ${nano(line.paidWeekNano)} <span class="sub">· account use at list price today ${nano(line.listTodayNano)} · this week ${nano(line.listWeekNano)} (not added)</span></p>` : '';
  return `<div class="told-line"><p><span class="${p?.running && !p.parked ? 'on' : ''}">${run}</span>${done}</p>${line.next ? `<p>next: <span class="v">${esc(line.next)}</span></p>` : ''}${cost}</div>`;
}

// The project's head: the switcher row, its name, and its tab row with the short answer for each tab.
function projHead(key, tab, p) {
  const lines = state.lines[key] ?? {};
  const c = esc(colour(p));
  const name = esc(p?.name ?? key);
  const switchTab = (v) => CONTRIBUTION_TABS.includes(tab) && !isContributions(v) ? 'posts' : tab;
  const link = (k) => `<a id="ptab-${k}" href="#project/${encodeURIComponent(key)}/${k}" aria-selected="${k === tab}">${TAB_LABEL[k]}${PROJECT_TABS.includes(k) ? ` <span>${esc(lines[k] ?? '')}</span>` : ''}</a>`;
  const regular = tabsOf(key).map(link).join('');
  const tabs = isContributions(p) ? `${CONTRIBUTION_TABS.map(link).join('')}
    <details class="pr-more"${cur.more ? ' open' : ''}><summary>More${PROJECT_TABS.includes(tab) ? ` · ${TAB_LABEL[tab]}` : ''}</summary><div>${regular}</div></details>` : regular;
  return `<div class="chips" aria-label="Project">${state.projects.map((v) => `<a aria-current="${v.key === key}" style="--p:${esc(colour(v))}" href="#project/${encodeURIComponent(v.key)}/${switchTab(v)}">${esc(v.name)}${v.waiting ? `<sup>${esc(v.waiting)}</sup>` : ''}</a>`).join('')}</div>
    <header class="proj-h" style="--p:${c}"><h1>${name}</h1>${cur.tab === 'contributions' ? '' : told(key, p)}</header>
    <nav class="ptabs" aria-label="${name}" style="--p:${c}">${tabs}</nav>`;
}

async function fetchLines(key, again = false) {
  if (state.down) {
    state.lines[key] = {};
    return;
  }
  if (state.pending.has(key) && !again) return;
  state.pending.add(key);
  try {
    // what it is doing is on Home's line for the project
    const of = `project=${encodeURIComponent(key)}`;
    // the right column's agents and plan are left out when they can't be read
    const [answer, all, agents, plan] = await Promise.all([request(`/api/projects?${of}`), request('/api/home'),
      request(`/api/agents?${of}`).catch(() => null), request(`/api/plan?${of}`).catch(() => null)]);
    state.lines[key] = answer.lines ?? {};
    // a project with no ledger has no Hillclimb: its address goes to the project's Posts
    if (cur?.kind === 'project' && cur.project === key && cur.tab === 'hillclimb' && !hasLedger(key)) location.replace(`#project/${encodeURIComponent(key)}/posts`);
    state.told[key] = all.projects.find((line) => line.key === key);
    state.column[key] = { line: state.told[key], tries: all.tries.filter((t) => t.project === key), agents: agents?.agents ?? [], plan };
  } catch (e) {
    if (state.down) return;
    toast(e.message);
    state.lines[key] = {};
  } finally {
    state.pending.delete(key);
  }
  if (cur?.project === key || cur?.kind === 'post' || cur?.kind === 'research') paint();
}

async function fetchProjects(poll = false) {
  if (state.down) return;
  const r = cur;
  try {
    const [projects, asked] = await Promise.all([request('/api/projects'), poll ? null : request('/api/calls')]);
    if (cur !== r) return;
    state.projects = projects;
    // the questions Home draws open, those of no project too
    if (asked) state.open = asked.calls.filter((call) => call.state === 'open').length;
    // A project still being classified or checked counts this visible page as a view, so the worker may check GitHub.
    const p = cur.kind === 'project' ? projectInfo(cur.project) : null;
    if (p && !document.hidden && (!p.kind || p.contribution?.state === 'checking')) {
      request(`/api/contributions?project=${encodeURIComponent(cur.project)}`).catch(() => {});
    }
  } catch {
    return; // the banner already says there is no connection
  } finally {
    if (cur === r && r.kind === 'project') {
      clearTimeout(projectTimer);
      // The first project list can arrive before local repository discovery.
      const p = projectInfo(r.project);
      const wanted = Boolean(r.wanted) && projectPolls < 90;
      const checking = p?.contribution?.state === 'checking' && projectPolls < 30;
      const discovering = !p?.kind && !p?.contribution && projectPolls < 5;
      if (!document.hidden && (checking || discovering || wanted)) {
        projectPolls += 1;
        projectTimer = setTimeout(() => fetchProjects(true), 2000);
      }
    }
  }
  setProjects(state.projects);
  if (r.kind === 'project' && parse(location.hash).tab !== r.tab) return route();
  paint();
}

function setDown(v) {
  if (state.down === v) return;
  state.down = v;
  if (v) {
    slow = false;
    clearTimeout(slowTimer);
    const t = document.getElementById('toast');
    t.classList.remove('show');
    t.textContent = '';
  }
  paint();
}

// Marks the connection to the panel as gone or back. A loss turns the live mark to `no connection` at
// once; the bar, the connection toast and the disabled answers follow only after OFFLINE_MS with no
// connection at all. Any answer or open stream clears all of it at once.
function setOffline(v) {
  if (v) {
    if (state.offline) return;
    state.offline = true;
    clearTimeout(offlineTimer);
    offlineTimer = setTimeout(() => {
      offlineTimer = null;
      if (!state.offline) return;
      state.lost = true;
      paint();
      toast(NO_LINK);
    }, OFFLINE_MS);
    paint();
    return;
  }
  clearTimeout(offlineTimer);
  offlineTimer = null;
  if (!state.offline && !state.lost) return;
  state.offline = false;
  state.lost = false;
  hideLinkToast();
  paint();
}

// Takes down a toast that only said the connection to the panel was gone.
function hideLinkToast() {
  const t = document.getElementById('toast');
  if (t.textContent === NO_LINK && t.classList.contains('show')) {
    t.classList.remove('show');
    t.textContent = '';
  }
}

function retry() {
  clearTimeout(offlineTimer);
  offlineTimer = null;
  state.offline = false;
  state.lost = false;
  state.down = false;
  slow = false;
  clearTimeout(slowTimer);
  errors.clear();
  hideLinkToast();
  paint();
  connect();
  fetchProjects();
  reload();
}

// The five screens of the number keys and of the phone's bottom bar.
const screens = () => [['home', 'Home', '⌂', '#home'], ['project', 'Projects', '▤', `#project/${encodeURIComponent(state.lastProject || state.projects[0]?.key || '')}`],
  ['chat', 'Chat', '›_', `#chat/${encodeURIComponent(state.lastChat || 'main')}`], ['agents', 'Agents', '●', '#agents'], ['costs', 'Costs', '▮', '#costs']];

// The left bar, the bottom bar, the live mark and the theme button. Drawn only when it changed.
let chromeKey = '';
function chrome() {
  const waiting = state.open;
  const screen = { home: 'home', projects: 'project', project: 'project', post: 'project', research: 'project', chat: 'chat', agents: 'agents', costs: 'costs', setup: 'agents' }[cur.kind];
  const link = ([k, label, icon, href]) => {
    const badge = k === 'home' && waiting ? `<span class="badge" aria-label="${waiting} to answer">${waiting}</span>` : '';
    // on a phone, Projects is the side bar's list
    return `<a href="${k === 'project' ? '#projects' : href}" aria-current="${screen === k ? 'page' : 'false'}"><span class="ico" aria-hidden="true">${icon}</span><span>${label}</span>${badge}</a>`;
  };
  const live = state.down ? ['bad', 'stopped'] : state.offline ? ['warn', 'no connection'] : ['ok', 'running'];
  const bottom = screens().map(link).join('');
  const left = rail(state.projects, {
    page: cur.kind === 'research' && cur.id ? '' : cur.kind, project: headKey(cur), waiting,
    chat: `#chat/${encodeURIComponent(state.lastChat || 'main')}`,
  });
  const theme = state.theme === 'dark' ? 'light' : 'dark';
  const key = `${left}|${bottom}|${live.join()}|${theme}|${state.theme}`;
  if (key === chromeKey) return;
  chromeKey = key;
  $('#rail').innerHTML = left;
  $('.bottom').innerHTML = bottom;
  $('#live').className = `live ${live[0]}`;
  $('#live').textContent = `● ${live[1]}`;
  $('#themeBtn').textContent = theme;
}

function banner() {
  const b = state.down ? ['bad', DOWN_BANNER] : state.lost ? ['warn', NO_LINK] : null;
  return b ? `<div class="banner ${b[0]}"><span>${b[1]}</span><button class="btn" data-act="retry">Try now</button></div>` : '';
}

// Set before anything is drawn: a project's colour is worked out from the theme on the page.
function setTheme(theme) {
  state.theme = theme;
  document.documentElement.dataset.theme = theme;
  markBackground();
}

// Whether the page's current background is light, so a project colour is darkened to read on
// it: the shipped stylesheet and the server's generated theme can each make it light.
function markBackground() {
  const bg = getComputedStyle(document.documentElement).getPropertyValue('--bg').trim();
  const rgb = [1, 3, 5].map((i) => parseInt(bg.slice(i, i + 2), 16) / 255);
  const lum = rgb.some(Number.isNaN) ? 0 : rgb.map((c) => (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4))
    .reduce((sum, c, i) => sum + c * [0.2126, 0.7152, 0.0722][i], 0);
  document.documentElement.dataset.bg = lum > 0.35 ? 'light' : 'dark';
}

// The stream's `theme` event carries the server's generated theme stylesheet, the same rule the
// page's HTML carries in <style id="theme"> before </head>, so an edit repaints an open page with
// no reload. The server sends the marker /*none*/ when the page's own stylesheet applies.
const NO_THEME = '/*none*/';
function applyTheme(css) {
  let style = document.getElementById('theme');
  if (!css || css.trim() === NO_THEME) { if (style) style.remove(); markBackground(); return; }
  if (!style) {
    style = document.createElement('style');
    style.id = 'theme';
    document.head.appendChild(style);
  }
  if (style.textContent !== css) style.textContent = css;
  markBackground();
}

function toggleTheme() {
  setTheme(state.theme === 'dark' ? 'light' : 'dark');
  try {
    localStorage.setItem(THEME_KEY, state.theme);
  } catch {
    // storage is off: the choice lasts this visit
  }
  paint();
}

// Move to the project's previous or next tab, from a project page or a post or report of one.
function stepTab(by) {
  const data = cache.get(cur.addr);
  const project = cur.project || data?.project || '';
  const tab = cur.kind === 'project' ? cur.tab : cur.kind === 'post' ? 'posts' : cur.kind === 'research' ? 'research' : '';
  if (!project || !tab) return false;
  const tabs = isContributions(projectInfo(project)) ? [...CONTRIBUTION_TABS, ...tabsOf(project)] : tabsOf(project);
  const i = tabs.indexOf(projectTab(tab, cur.id));
  location.hash = `project/${encodeURIComponent(project)}/${tabs[(i + by + tabs.length) % tabs.length]}`;
  return true;
}

function openSearch() {
  search.open(ctx());
}

function keysSheet() {
  openSheet(`<h2 class="v">Keys</h2><dl class="keys">${KEYS.map(([k, v]) => `<dt><kbd>${k}</kbd></dt><dd>${v}</dd>`).join('')}</dl><button class="btn" data-act="close">Close</button>`, 'Keys');
}

// The handler a module exports under part (act, submit or input) for name: the open tab first, then every module.
function handler(part, name) {
  for (const mod of [TABS[cur.tab], ...MODULES]) {
    const fn = mod[part]?.[name];
    if (fn) return fn;
  }
  return undefined;
}

// Between a phone and a wide window the right column is under a button.
function setAside(open) {
  document.documentElement.dataset.aside = open ? 'open' : '';
  $('#asideBtn').setAttribute('aria-expanded', String(open));
}

// `N more` under a checklist or changelog: its extra rows show, or go back to the first ones.
function toggleFold(el) {
  const open = el.previousElementSibling.classList.toggle('open');
  el.setAttribute('aria-expanded', String(open));
  el.textContent = open ? 'show fewer' : `${el.dataset.n} more`;
}

function act(el) {
  switch (el.dataset.act) {
    case 'image': showImage(el.dataset.src, el.dataset.title); return;
    case 'unfold': toggleFold(el); return;
    case 'copy': copy(el.dataset.text); return;
    case 'palette': openSearch(); return;
    case 'theme': toggleTheme(); return;
    case 'aside': setAside(document.documentElement.dataset.aside !== 'open'); return;
    case 'railfold': foldRail(); return;
    case 'railsec': foldSection(el.dataset.v); chrome(); return;
    case 'close': closeOverlay(); return;
    case 'retry': retry(); return;
    default: handler('act', el.dataset.act)?.(el, ctx());
  }
}

function route() {
  projectPolls = 0;
  clearTimeout(projectTimer);
  clearTimeout(contributionTimer);
  const next = parse(location.hash);
  if (next.kind === 'project') {
    state.lastProject = next.project;
    visit(next.project);
  }
  if (next.kind === 'chat') state.lastChat = next.project;
  if (cur && cur.addr !== next.addr) spots.set(cur.addr, window.scrollY);
  cur = next;
  slow = false;
  clearTimeout(slowTimer);
  // A project tab's head line may have moved while another tab was shown: it is drawn from the kept line, then fetched again.
  if (next.kind === 'project' && !state.down) fetchLines(next.project, true);
  closeOverlay();
  setAside(false);
  paint();
  connect();
  load();
  fetchProjects();
}

// Keep More open through a background refresh, but not after leaving the menu.
document.addEventListener('toggle', (e) => {
  if (e.target.matches?.('.pr-more')) cur.more = e.target.open;
}, true);

document.addEventListener('click', (e) => {
  const menu = $('.pr-more[open]');
  if (menu && !e.target.closest?.('.pr-more summary')) menu.open = false;
  const el = e.target.closest?.('[data-act]');
  if (el && !el.disabled) {
    act(el);
    return;
  }
  if (e.target.id === 'overlay') closeOverlay();
});

document.addEventListener('submit', (e) => {
  e.preventDefault();
  const form = e.target;
  if (form.dataset.form) handler('submit', form.dataset.form)?.(form, ctx());
});

// A box he types in is kept by its data-draft key, so its text comes back after a tab change; an emptied box forgets it.
document.addEventListener('input', (e) => {
  const key = e.target.dataset?.draft;
  if (key === undefined) return;
  if (e.target.value === '') drafts.delete(key);
  else drafts.set(key, e.target.value);
});

// data-input: text boxes on input; selects and checkboxes on change.
const onField = (e) => {
  const el = e.target;
  if (!el.dataset?.input) return;
  const choice = el.tagName === 'SELECT' || el.type === 'checkbox' || el.type === 'radio';
  if (choice !== (e.type === 'change')) return;
  handler('input', el.dataset.input)?.(el, ctx());
};
document.addEventListener('input', onField);
document.addEventListener('change', onField);

document.addEventListener('keydown', (e) => {
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
    e.preventDefault();
    openSearch();
    return;
  }
  if (e.key === 'Escape') {
    setAside(false);
    closeOverlay();
    document.activeElement?.blur();
    return;
  }
  if (e.target.matches?.('input, textarea, select') || e.metaKey || e.ctrlKey || e.altKey) return;
  // The browser turns these keys into a click on the elements left out here, and the click handler acts on that.
  if ((e.key === 'Enter' || e.key === ' ') && e.target.matches?.('[data-act]') && !e.target.matches?.('a, button, input, textarea, select, summary')) {
    e.preventDefault();
    act(e.target);
    return;
  }
  const own = TABS[cur.tab].keys?.[e.key];
  if (own) {
    e.preventDefault();
    own(ctx(), e);
    return;
  }
  if (e.key === '[' || e.key === ']') {
    if (stepTab(e.key === '[' ? -1 : 1)) e.preventDefault();
  } else if (/^[1-5]$/.test(e.key)) {
    location.hash = screens()[e.key - 1][3];
  } else if (e.key === '6') {
    location.hash = 'setup';
  } else if (e.key === '/') {
    e.preventDefault();
    openSearch();
  } else if (e.key === '?') {
    keysSheet();
  } else if (e.key === 't') {
    toggleTheme();
  }
});

document.addEventListener('visibilitychange', () => {
  if (document.hidden) {
    clearTimeout(projectTimer);
    clearTimeout(contributionTimer);
    if (es) es.close();
    es = null;
    shown = '';
    stopHillclimb();
    return;
  }
  connect();
  const p = projectInfo(cur.project);
  if (cur.kind === 'project' && (p?.contribution?.state === 'checking' || cur.wanted)) fetchProjects(true);
  reload();
});

let saved = 'dark';
try {
  saved = localStorage.getItem(THEME_KEY) === 'light' ? 'light' : 'dark';
} catch {
  // storage is off: dark
}
setTheme(saved);
window.addEventListener('hashchange', route);
route();

// Today's paid money behind each project moves as calls run: the list is fetched again each minute while in sight.
const PROJECTS_REFRESH_MS = 60000;
setInterval(() => {
  if (!document.hidden && !state.down) {
    fetchProjects();
    refreshLine();
  }
}, PROJECTS_REFRESH_MS);

import { ago, esc, head, colour, money, showImage, copy, toast } from './lib.js';
import calls, { question } from './calls.js';
import { allowanceMini } from './costs.js';
import posts, { inline, inlineText } from './posts.js';
import { feedSection, feedAct, loadFeed, showFresh, markOpened, noteHome, visitSince } from './feed.js';

// Home: one thin line of what is working and how to ask, what needs him in questions and plans, and the feed of
// everything; agents, the allowance and what to try in the right column. Also a project page's right column.
const AGENT_ROWS = 8;
const AGENT_ORDER = { failed: 0, again: 1, done: 2, stopped: 3 };
const OVER = ['done', 'failed', 'stopped'];
let folds = { agents: null, tries: null };
const isWide = () => window.matchMedia('(min-width: 760px)').matches;

const short = (text = '', max) => {
  if (text.length <= max) return text;
  const part = text.slice(0, max - 1);
  const words = /\s/.test(text[max - 1]) ? part : part.replace(/\S+$/, '');
  return `${words.trimEnd() || part}…`;
};

// One thin line above everything else on Home: how many agents are working, and the link to ask for something.
const workingLine = (data) => `<p class="home-work">${data.working} ${data.working === 1 ? 'agent is' : 'agents are'} working. <a href="#chat/main">Ask for something</a></p>`;

// Keep an expanded project open when a live update redraws Home.
const decisionRow = (p) => {
  const key = encodeURIComponent(p.key);
  const count = p.decisions.length;
  const open = document.getElementById(`decisions-${key}`)?.open;
  return `<details id="decisions-${key}"${open ? ' open' : ''}><summary><span class="bar" style="--p:${esc(colour(p))}"></span>${esc(p.name)} <span class="sub">${count} ${count === 1 ? 'decision' : 'decisions'}</span></summary>
    <ul>${p.decisions.map((d) => `<li><a href="#project/${key}/plan/${encodeURIComponent(d.id)}">${d.number ? `${esc(d.number)}. ` : ''}${inlineText(d.title)}</a></li>`).join('')}</ul></details>`;
};

// A waiting ask of a root chat: it needs him (its question is in the inbox), newest first.
const askRow = (ask) => `<li class="ask"><span class="v">${esc(ask.text)}</span><span class="sub">${ask.chat ? `${esc(ask.chat)} · ` : ''}${esc(ask.phase)}${ask.timesAsked > 1 ? ` · asked ${ask.timesAsked} times` : ''}${ask.note ? ` · ${esc(ask.note)}` : ''}</span></li>`;
const askBlock = (data) => {
  const asks = data.asks || [];
  if (!asks.length) return '';
  return `<div class="asks">${head('ASKS', `${asks.length} waiting`)}<ol class="ask-list">${asks.map(askRow).join('')}</ol></div>`;
};

// The asks Frank is still working on (open or paused): not NEEDS YOU, since nothing is asked of him yet.
// They stay in sight here, newest first, with the chat and how many times he asked.
const workingAsks = (data) => {
  const asks = data.workingAsks || [];
  if (!asks.length) return '';
  const count = (phase) => asks.filter((ask) => ask.phase === phase).length;
  const parts = [['open', count('open')], ['paused', count('paused')]]
    .filter(([, n]) => n > 0).map(([name, n]) => `${n} ${name}`);
  return `<section aria-label="Asks Frank is working on">${head('ASKS', parts.join(' · '))}<ol class="ask-list">${asks.map(askRow).join('')}</ol></section>`;
};

// NEEDS YOU is drawn only while a question is open or in its undo window, a waiting ask of a root chat, or a plan decision waits.
// Keep a just-answered card while its undo time runs; with nothing waiting there is no section at all.
const needsYou = (ctx, data) => {
  const now = Date.now();
  const shown = data.calls.filter((call) => call.state === 'open' || (call.state === 'sending' && call.sendsAt > now));
  const asks = data.asks || [];
  const projects = data.projects.filter((p) => p.decisions?.length);
  if (!shown.length && !asks.length && !projects.length) return '';
  const open = shown.filter((call) => call.state === 'open').length;
  const questions = shown.length ? `<ol class="qs">${shown.map((call) => question(ctx, call, { calls: data.calls })).join('')}</ol>` : '';
  const decisions = projects.length ? `<div class="plan-decs">${head('Decisions in plans')}${projects.map(decisionRow).join('')}</div>` : '';
  return `<section aria-label="Needs you">${head('NEEDS YOU', open ? `${open} to answer` : '')}${questions}${askBlock(data)}${decisions}</section>`;
};

// On a touch screen Dismiss is out of sight at rest: a swipe to the left or a long press on the row shows it,
// a swipe back or a touch elsewhere puts it away.
const SWIPE = 48;
const SLOP = 10;
const LONG_PRESS_MS = 500;
let revealed = null; // the try id whose Dismiss is shown
let press = null; // the touch in progress on a try row
let swallow = false; // the click that ends a swipe or a long press does nothing

const reveal = (id) => {
  revealed = id;
  for (const row of document.querySelectorAll('[data-try]')) row.classList.toggle('open', row.dataset.try === id);
};

const endPress = () => {
  clearTimeout(press?.timer);
  press = null;
};

document.addEventListener('pointerdown', (event) => {
  swallow = false;
  endPress();
  const id = event.target.closest?.('[data-try]')?.dataset.try;
  if (revealed && id !== revealed) reveal(null);
  if (!id || event.pointerType === 'mouse') return;
  const timer = setTimeout(() => {
    reveal(id);
    swallow = true;
  }, LONG_PRESS_MS);
  press = { id, x: event.clientX, y: event.clientY, timer };
});
document.addEventListener('pointermove', (event) => {
  if (!press) return;
  const dx = event.clientX - press.x;
  const dy = event.clientY - press.y;
  if (Math.abs(dx) > SLOP || Math.abs(dy) > SLOP) clearTimeout(press.timer);
  if (Math.abs(dx) < SWIPE || Math.abs(dx) < Math.abs(dy)) return;
  reveal(dx < 0 ? press.id : null);
  swallow = true;
  endPress();
});
document.addEventListener('pointerup', endPress);
document.addEventListener('pointercancel', endPress);
document.addEventListener('click', (event) => {
  if (!swallow) return;
  swallow = false;
  event.preventDefault();
  event.stopPropagation();
}, true);

// A row of TRY THIS. Look and Open send tried as opened once they have done their work; Copy only copies; Dismiss sends dismissed.
const tryRow = (t, projects, act = 'tried') => {
  const project = projects.find((p) => p.key === t.project);
  const id = esc(t.id);
  const action = t.picture ? `<button class="btn" data-act="${act}" data-work="look" data-id="${id}" data-src="${esc(t.picture)}" data-title="${esc(t.title)}">Look</button>`
    : t.link ? `<a class="btn" href="${esc(t.link)}"${t.link.startsWith('#') ? '' : ' target="_blank" rel="noopener"'} data-act="${act}" data-work="open" data-id="${id}">Open</a>`
      : t.copy ? `<button class="btn" data-act="${act}" data-work="copy" data-id="${id}" data-text="${esc(t.copy)}">Copy command</button>` : '';
  const thumb = t.picture ? `<img class="thumb" src="${esc(t.picture)}" alt="">` : '';
  return `<li class="file${t.id === revealed ? ' open' : ''}" data-try="${id}">${project ? `<span class="bar" style="--p:${esc(colour(project))}"></span>` : ''}<span class="file-t">
      <span class="v">${inline(t.title)}</span><span class="sub">${project ? `${esc(project.name)} · ` : ''}${inline(t.body)}</span></span>${thumb}${action}<button class="dismiss" data-act="${act}" data-work="dismiss" data-id="${id}" aria-label="Dismiss ${esc(t.title)}">×</button></li>`;
};

// The heading stays in sight when the list is folded away.
const sideBlock = (key, title, meta, open, body) => `<section class="side-block side-${key}${open ? ' open' : ''}" data-fold="${key}">
  <button class="sec fold-h" type="button" data-act="fold" data-fold="${key}" aria-expanded="${open}">
    <span class="sec-t">${title}</span><span class="sec-m">${esc(meta)}</span><span class="rule"></span><span class="chev" aria-hidden="true">${open ? '▾' : '▸'}</span>
  </button>
  <div class="fold-b">${body}</div>
</section>`;

const setFold = (el, open) => {
  el.closest('.side-block').classList.toggle('open', open);
  el.setAttribute('aria-expanded', String(open));
  el.querySelector('.chev').textContent = open ? '▾' : '▸';
};

// Until the heading is clicked, turning a phone sideways can open or close the list.
window.matchMedia('(min-width: 760px)').addEventListener('change', (event) => {
  const el = document.querySelector('.side-agents .fold-h');
  if (el && folds.agents === null) setFold(el, event.matches);
});

// Use the same confirmed latest attempt as the Agents drawer.
const restarted = (a) => a.state === 'failed' && Boolean(a.successor);

// inlineText returns escaped HTML. Shorten its visible text, not Markdown, tags or entities.
const agentText = (text, max) => {
  const span = document.createElement('span');
  span.innerHTML = inlineText(text);
  return esc(short(span.textContent, max));
};

const agentRow = (a, projects) => {
  const project = projects.find((p) => p.key === a.project);
  const [style, outcome] = a.state === 'done' ? ['ok', '✓ finished']
    : a.state === 'stopped' ? ['sub', '· stopped']
      : a.state === 'again' ? ['again', '✗ started again'] : ['bad', '✗ failed'];
  const reason = (a.state === 'failed' || a.state === 'again') && a.doing?.trim() ? `<span class="sub ag-reason">${agentText(a.doing, 72)}</span>` : '';
  const helpers = a.helpers ? `${a.helpers} helper${a.helpers === 1 ? '' : 's'}` : '';
  const detail = [a.since ? ago(a.since) : '', helpers].filter(Boolean).join(' · ');
  return `<li class="ag-row"><a href="#agents/${esc(encodeURIComponent(a.id))}" style="--p:${esc(colour(project))}"><span class="sw" aria-hidden="true"></span>
    <span class="ag-main"><span class="v">${agentText(a.job?.trim() || a.name, 96)}</span>${reason}</span>
    <span class="ag-meta"><span class="${style}">${esc(outcome)}</span><span class="sub">${esc(detail)}</span></span></a></li>`;
};

const agentsBlock = (data) => {
  // Only chat-started leads appear here.
  const all = data.agents.filter((a) => !a.parent && !a.scheduled);
  const over = all.filter((a) => OVER.includes(a.state))
    .map((a) => restarted(a) ? { ...a, state: 'again' } : a)
    .sort((x, y) => AGENT_ORDER[x.state] - AGENT_ORDER[y.state] || y.since - x.since);
  const failed = over.filter((a) => a.state === 'failed').length;
  const again = over.filter((a) => a.state === 'again').length;
  const finished = over.filter((a) => a.state === 'done').length;
  const working = data.working ?? 0;
  const meta = [failed && `${failed} failed`, again && `${again} started again`, finished && `${finished} finished`, `${working} working`].filter(Boolean).join(' · ');
  const rows = over.slice(0, AGENT_ROWS).map((a) => agentRow(a, data.projects)).join('');
  return sideBlock('agents', 'AGENTS', meta, folds.agents ?? isWide(), `<ul class="ag-list">${rows}</ul>
    ${over.length ? `<a class="more" href="#agents">all${over.length > AGENT_ROWS ? ` ${esc(over.length)}` : ''}</a>` : ''}
    <p class="ag-work"><a href="#agents">${esc(working)} working</a></p>`);
};

const tryThis = (data) => (data.tries.length
  ? sideBlock('tries', 'TRY THIS', data.tries.length, folds.tries ?? false, `<ul class="files">${data.tries.map((t) => tryRow(t, data.projects)).join('')}</ul>`)
  : '');

const column = (ctx, data) => `${agentsBlock(data)}${data.costs ? allowanceMini(ctx, data.costs) : ''}${tryThis(data)}`;

// A project page's right column: what it is, who runs now, what comes next, how far its plan is, what to try.
// Only the contents: app.js wraps them in the page's aside.
const RUNNING_SHOWN = 3;
const COST_FIELDS = ['paidTodayNano', 'listTodayNano', 'paidWeekNano', 'listWeekNano'];
const hasCost = (line) => COST_FIELDS.some((k) => line?.[k] != null);
const nanoMoney = (nano) => (nano == null ? '–' : money(nano / 1e9));
export const projectColumn = (key, p, { line, tries, agents, plan }) => {
  const running = agents.filter((a) => !OVER.includes(a.state));
  const shown = running.slice(0, RUNNING_SHOWN);
  const rest = running.length - shown.length;
  const steps = plan ? plan.done + plan.open : 0;
  const page = `#project/${encodeURIComponent(key)}`;
  const costBlock = hasCost(line) ? `<section>${head('COST', 'today and this week')}<ul class="costs-now">
      <li><span class="cost-label">Today</span> <span class="v">paid ${nanoMoney(line.paidTodayNano)}</span> <span class="sub">· account use at list price ${nanoMoney(line.listTodayNano)}</span></li>
      <li><span class="cost-label">This week</span> <span class="v">paid ${nanoMoney(line.paidWeekNano)}</span> <span class="sub">· account use at list price ${nanoMoney(line.listWeekNano)}</span></li>
    </ul><p class="sub">Paid money and account use at list price are never added together.</p></section>` : '';
  return `${costBlock}${line?.about ? `<p class="about-p">${inline(line.about)}</p>` : ''}
    ${running.length ? `<section>${head('RUNNING NOW', String(running.length))}<ul class="now now-lines">${shown.map((a) => `<li><a href="#agents/${encodeURIComponent(a.id)}"><span class="v">${inlineText(a.job)}</span> <span class="sub">${inlineText(a.name)} · ${inlineText(a.doing)}</span></a></li>`).join('')}</ul>${rest ? `<a class="more" href="${page}/agents">and ${rest} more</a>` : ''}</section>` : ''}
    ${line?.next ? `<section>${head('NEXT STEP')}<p class="v">${inline(line.next)}</p></section>` : ''}
    ${steps ? `<section>${head('PLAN', `${plan.done} of ${steps} done`, `<a class="more" href="${page}/plan">all →</a>`)}<div class="progress" aria-hidden="true">${Array.from({ length: steps }, (_, i) => `<i class="${i < plan.done ? 'on' : ''}"></i>`).join('')}</div></section>` : ''}
    ${tries.length ? `<section>${head('TRY THIS', 'ready to open')}<ul class="files">${tries.map((t) => tryRow(t, [], 'ptried')).join('')}</ul></section>` : ''}
    ${location.hash.split('?')[0].split('/')[2] === 'chat' ? '' : `<a class="btn" href="${page}/chat">Open the chat</a>`}`;
};

// Replay changes received during a load, even when the cached page also shows them immediately.
let early = null;

// Puts project line changes into the data: a gone line is dropped, a changed one replaces its line or joins the list.
const applyLines = (data, set, gone) => {
  data.projects = data.projects.filter((p) => !gone.includes(`project:${p.key}`));
  for (const [id, line] of Object.entries(set)) {
    const at = data.projects.findIndex((p) => `project:${p.key}` === id);
    if (at >= 0) data.projects[at] = line;
    else data.projects.push(line);
  }
  data.working = data.projects.reduce((n, p) => n + (p.running ?? 0), 0);
};

// Only project lines carry the working count. An agent change leaves it alone.
const applyRows = (data, set, gone) => {
  const lines = {};
  const agents = new Map(data.agents.map((a) => [a.id, a]));
  const removed = [];
  for (const id of gone) {
    if (id.startsWith('project:')) removed.push(id);
    else agents.delete(id);
  }
  for (const [id, row] of Object.entries(set)) {
    if (id.startsWith('project:')) lines[id] = row;
    else agents.set(id, { ...row, id });
  }
  if (removed.length || Object.keys(lines).length) applyLines(data, lines, removed);
  data.agents = [...agents.values()];
};

// The button of a try row: does its work, then says it was opened or dismissed.
const useTry = (el, ctx) => {
  const work = el.dataset.work;
  if (work === 'look') showImage(el.dataset.src, el.dataset.title);
  if (work === 'copy') {
    copy(el.dataset.text);
    return;
  }
  return tried(ctx, el.dataset.id, work === 'dismiss' ? 'dismissed' : 'opened');
};

// Takes a try off the list for good, then draws Home again without it.
const tried = async (ctx, id, result) => {
  if (!await ctx.send('tried', { id, result })) return;
  if (result === 'opened') markOpened(id);
  // on a project page the column is read again
  if (!ctx.data.tries) return ctx.reload();
  ctx.data.tries = ctx.data.tries.filter((t) => t.id !== id);
  ctx.redraw();
};

export default {
  name: 'home',
  keys: calls.keys,
  show: () => ['home', 'agents'],
  also: ['calls', 'posts', 'plan'],
  // A live change to project lines or agents goes into data, and the page is drawn from it; only what differs is touched.
  rows: (ctx, set, gone) => {
    if (early) early.push({ set, gone });
    if (!ctx.data) return;
    applyRows(ctx.data, set, gone);
    ctx.redraw();
  },
  load: async (ctx) => {
    const log = [];
    early = log;
    try {
      const home = await ctx.get('home', { since: String(visitSince()) });
      noteHome(home);
      let agents = [];
      try {
        agents = (await ctx.get('agents')).agents ?? [];
      } catch {
        // the working count still comes from Home
      }
      let costs = null;
      try {
        costs = await ctx.get('costs');
      } catch {
        // the allowance block is left out
      }
      await loadFeed(ctx);
      const data = { ...home, costs, agents };
      for (const change of log) applyRows(data, change.set, change.gone);
      return data;
    } finally {
      if (early === log) early = null;
    }
  },
  // the right column comes in as ctx.column (app.js draws it inside .home here, so on a phone it sits above the feed).
  // With nothing waiting, the .feed-first class puts the feed before that column at every width (style.css).
  view: (ctx, data) => {
    const needs = needsYou(ctx, data);
    return `<div class="home${needs ? '' : ' feed-first'}">${workingLine(data)}${needs}${workingAsks(data)}${ctx.column ? `<div class="col-side">${ctx.column}</div>` : ''}${feedSection(ctx)}</div>`;
  },
  column,
  act: {
    ...feedAct,
    fold(el) {
      const open = !el.closest('.side-block').classList.contains('open');
      folds[el.dataset.fold] = open;
      setFold(el, open);
    },
    jump(el) {
      [...document.querySelectorAll('.home .qs > .q')].find((card) => card.dataset.row === el.dataset.q)?.scrollIntoView({ block: 'center' });
    },
    async feednew(el, ctx) {
      try {
        await showFresh(ctx);
      } catch (error) {
        toast(error.message);
        return;
      }
      ctx.redraw();
      document.querySelector('.feed-s').scrollIntoView({ block: 'start' });
    },
    // a feed row's own `I tried it` and `Undo` are the Posts tab's
    tried: (el, ctx) => (el.dataset.work ? useTry(el, ctx) : posts.act.tried(el, ctx)),
    // the same row in a project's column, where the tab's own `tried` is another one
    ptried: useTry,
  },
};

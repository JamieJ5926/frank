// The Posts tab: what matters in a project, newest first, and the box he posts a job or a question in.
// The markup is the mock-up's `post`, `postBox` and `postsTab`.
import { ago, clock, copy, count, esc, head, pn, showImage, toast } from './lib.js';
import calls, { afterAnswer, question } from './calls.js';
import voting, { votes } from './votes.js';
import { renderDoc, renderInline } from './markdown.js';

const DAY = 24 * 60 * 60 * 1000;
const TAGS = [['all', 'All'], ['calls', 'Your calls'], ['try', 'To try'], ['problem', 'Problems'], ['done', 'Finished'], ['mine', 'Yours']];
const SORTS = [['calls', 'Your calls first'], ['new', 'Newest'], ['top', 'Top']];
const KIND = {
  call: 'your call', try: 'to try', done: 'finished', problem: 'problem', chose: 'you chose', job: 'your job', ask: 'your question',
  research: 'research', mockup: 'mock-up', note: 'note', landed: 'change landed', install: 'installed', message: 'message',
};
const NEW = { job: ['A job', 'What should get done?'], ask: ['A question', 'What do you want to know?'] };

let tag = 'all';
let sort = 'calls';
let kind = 'job'; // what the box posts
const rows = new Map(); // project -> how many rows he has asked for
const opened = new Set(); // posts whose details he opened
const chatOffers = new Set(); // projects with a post that still has no chat to take it

const dis = (ctx) => (ctx.down ? ' disabled' : '');
export const inline = (text) => renderInline(text, null);
// For a title already inside a link: a Markdown link shows its text only.
export const inlineText = (text) => renderInline(text, null, true);
const when = (at) => (Date.now() - at < DAY ? ago(at) : clock(at));
const pageOf = (post) => `#${['research', 'mockup', 'note'].includes(post.kind) ? 'research' : 'post'}/${encodeURIComponent(post.id)}`;
// a name that only repeats the title is not shown twice
const key = (text) => String(text ?? '').replace(/\s/g, '').toLowerCase();
const who = (post) => `<div class="q-who">${pn(post.project)}${post.who && key(post.who) !== key(post.title) ? `<span>${esc(post.who)}</span>` : ''}<span>${esc(post.date || when(post.at))}</span><span class="tag ${esc(post.kind)}">${esc(KIND[post.kind] ?? post.kind)}</span>${post.takenUp ? '<span class="tag chose">✓ carried on</span>' : ''}</div>`;
const replies = (post) => `<a class="replies" href="${pageOf(post)}">${post.replies ? count(post.replies, 'reply', 'replies') : 'reply'}</a>`;
// opening a thing to try (look, open) counts as having opened it; copy only copies
const marks = (post, work) => (post.kind === 'try' ? ` data-act="tried" data-work="${work}" data-id="${esc(post.id)}"` : '');
const picture = (post, cls) => (post.picture
  ? `<button class="${cls}"${marks(post, 'look') || ' data-act="image"'} data-src="${esc(post.picture)}" data-title="${esc(post.title)}" aria-label="Look at the picture"><img src="${esc(post.picture)}" alt="" loading="lazy"></button>` : '');

// a link inside this page opens in place, under the name of where it goes
const PLACE = { '#chat': 'Open chat', '#costs': 'See accounts', '#agents': 'See agents' };

// what to do with it: open it, or copy the command or the file's name
const action = (post) => (post.kind === 'landed' || post.kind === 'install' ? `<a class="btn" href="${pageOf(post)}">Open</a>`
  : post.link?.startsWith('#') ? `<a class="btn" href="${esc(post.link)}"${marks(post, 'open')}>${PLACE[post.link.split('/')[0]] ?? 'Open'}</a>`
  : post.link ? `<a class="btn" href="${esc(post.link)}" target="_blank" rel="noopener"${marks(post, 'open')}>Open</a>`
    : post.copy ? `<button class="btn" data-act="copy" data-text="${esc(post.copy)}">Copy</button>` : '');

const tried = (ctx, post) => (post.kind !== 'try' ? ''
  : post.tried ? `<span class="voted">✓ ${post.tried === 'opened' ? 'opened' : 'tried'} <button class="link" data-act="tried" data-id="${esc(post.id)}"${dis(ctx)}>Undo</button></span>`
    : `<button class="btn" data-act="tried" data-id="${esc(post.id)}" data-v="tried"${dis(ctx)}>I tried it</button>`);

const answered = (post) => (post.kind === 'chose' && post.answer ? `<span class="chose">You answered: ${esc(post.answer)}</span>` : '');

/// One post as a row of a list. `more.votes` and `more.go` are Home's feed's: arrows for a kind that has none here,
/// and a button of its own.
export const post = (ctx, item, more = {}) => `<li class="post" data-row="${esc(item.id)}">
    ${who(item)}
    <div class="post-mid"><div class="post-text"><p class="post-t"><a href="${pageOf(item)}">${inlineText(item.title)}</a>${answered(item)}</p>${item.kind !== 'chose' && (item.answer || item.body) ? `<div class="post-a">${renderDoc(item.answer || item.body, null)}</div>` : ''}${item.todos?.length ? todos(item.todos) : ''}${release(item)}</div>
    ${picture(item, 'post-pic')}</div>
    <div class="post-foot">${more.votes ?? votes(ctx, item)}${replies(item)}${item.times > 1 ? `<span class="times">×${item.times}</span>` : ''}<span class="grow"></span>${tried(ctx, item)}${more.go ?? ''}${action(item)}</div>${item.kind === 'chose' ? afterAnswer(ctx, item) : ''}</li>`;

// agent numbers stay out of sight until he asks for them
const details = (item) => {
  if (!item.details) return '';
  const open = opened.has(item.id);
  const { agent, number } = item.details;
  return `<p class="sub"><button class="link" data-act="details" data-id="${esc(item.id)}" aria-expanded="${open}">Details</button>${open ? ` ${esc([agent, number].filter(Boolean).join(' · '))}` : ''}</p>`;
};

// A finished post's checklist keeps six lines in view; a landed or install post's changelog keeps eight. `N more` under a
// list shows the rest: app.js' `unfold` toggles the list's `open` class, and style.css hides `.fold` rows while it is shut.
const TODO_FOLD = 6;
const LOG_FOLD = 8;
const LOG_GROUPS = ['New', 'Fixed', 'Faster', 'Behind the scenes'];
const TODO = { failed: ['✗', 'failed'], left: ['○', 'to do'], done: ['✓', 'done'], dropped: ['–', 'dropped'] };
const foldMore = (rest) => (rest > 0 ? `<button class="link more-btn" data-act="unfold" data-n="${rest}" aria-expanded="false">${rest} more</button>` : '');

// A finished post's checklist, in the order the server sends it: failed (with its blocker), to do, done, dropped.
const todos = (list) => {
  const lines = list.map((todo, n) => {
    const [mark, label] = TODO[todo.state];
    return `<li class="todo-${todo.state}${n >= TODO_FOLD ? ' fold' : ''}"><span class="todo-mark" role="img" aria-label="${label}">${mark}</span><span class="todo-text">${inline(todo.text)}${todo.blocker ? ` <span class="todo-why">${inline(todo.blocker)}</span>` : ''}</span></li>`;
  });
  return `<ul class="todo-list">${lines.join('')}</ul>${foldMore(list.length - TODO_FOLD)}`;
};

// A landed or install post's changelog: its lines in the fixed group order, each run under its heading. A line with a
// link is one link, opening in a new tab.
const changes = (list) => {
  let n = 0;
  const groups = LOG_GROUPS.map((group) => {
    // Older batches used project areas such as Chat and Portal instead of these headings.
    const lines = list.filter((change) => change.group === group || (group === 'Behind the scenes' && !LOG_GROUPS.includes(change.group)));
    if (!lines.length) return '';
    const start = n;
    const items = lines.map((change) => {
      const cls = n++ >= LOG_FOLD ? ' fold' : '';
      const text = change.link ? `<a href="${esc(change.link)}" target="_blank" rel="noopener">${inlineText(change.text)}</a>` : inline(change.text);
      return `<li class="log-line${cls}">${text}</li>`;
    }).join('');
    const fold = start >= LOG_FOLD ? ' fold' : '';
    return `<h4 class="log-group${fold}">${esc(group)}</h4><ul class="log-list${fold}">${items}</ul>`;
  }).join('');
  return n ? `<div class="log">${groups}</div>${foldMore(n - LOG_FOLD)}` : '';
};

const pad = (n) => String(n).padStart(2, '0');
// A landed or install post's build line: on this Mac since the time it was installed, or not yet.
const installLine = (item) => {
  if (!item.install) return '';
  const { installed, at } = item.install;
  const when = new Date(at);
  const text = installed ? `on this Mac${at ? ` since ${pad(when.getHours())}:${pad(when.getMinutes())}` : ''}` : 'comes with the next install';
  return `<p class="install-line">${text}</p>`;
};

// The build line and the changelog of a landed or install post, the same on a row and on the full post.
const release = (item) => `${installLine(item)}${item.changes?.length ? changes(item.changes) : ''}`;

/// The whole post, at the top of its own page.
export const full = (ctx, item) => `<article class="post full" data-row="${esc(item.id)}">${who(item)}
    <h1>${inline(item.title)}</h1>${item.answer ? `<p class="chose">✓ ${esc(item.answer)}</p>` : ''}${item.kind === 'chose' ? afterAnswer(ctx, item) : ''}${item.body ? `<div class="body q-why">${renderDoc(item.body, null)}</div>` : ''}
    ${item.todos?.length ? todos(item.todos) : ''}${release(item)}
    ${item.copy ? `<p class="q-why"><code>${esc(item.copy)}</code></p>` : ''}${picture(item, 'post-shot')}
    <div class="post-foot">${votes(ctx, item)}<span class="grow"></span>${tried(ctx, item)}${action(item)}</div>${details(item)}</article>`;

const box = (ctx) => {
  const id = `new-${esc(ctx.project)}`;
  return `<form class="postbox" data-form="post"><label class="vh" for="${id}">Post to this project</label>
    <input id="${id}" data-draft="${id}" placeholder="${NEW[kind][1]}" autocomplete="off"${dis(ctx)}>
    <div class="toggle" role="group" aria-label="Kind">${Object.entries(NEW).map(([k, [label]]) => `<button type="button" data-act="postkind" data-v="${k}" aria-pressed="${kind === k}">${label}</button>`).join('')}</div>
    <button class="btn primary"${dis(ctx)}>Post</button></form>`;
};

const bar = (counts) => `<div class="sortbar"><div class="tags" role="group" aria-label="Show">${TAGS.filter(([t]) => t === 'all' || t === tag || counts[t]).map(([t, label]) => `<button data-act="ptag" data-v="${t}" aria-pressed="${tag === t}">${label} <span>${counts[t] ?? 0}</span></button>`).join('')}</div>
    <div class="toggle" role="group" aria-label="Sort">${SORTS.map(([s, label]) => `<button data-act="psort" data-v="${s}" aria-pressed="${sort === s}">${label}</button>`).join('')}</div></div>`;

const lookRow = (item) => `<li class="file"><span class="file-t"><span class="v"><a href="${pageOf(item)}">${esc(item.title)}</a></span><span class="sub">${esc(when(item.at))}</span></span>${action(item)}</li>`;

const load = (ctx) => {
  const count = rows.get(ctx.project);
  return ctx.get('posts', { project: ctx.project, tag, sort, ...(count ? { count } : {}) });
};

// Asks again with what he just set. The buttons change at once; the list follows, unless he has set something else by then.
let turn = 0;
const again = async (ctx) => {
  turn += 1;
  const mine = turn;
  const { data } = ctx;
  ctx.redraw();
  try {
    const next = await load(ctx);
    if (mine !== turn || !data) return;
    Object.assign(data, next);
    ctx.redraw();
  } catch (error) {
    toast(error.message);
  }
};

const act = {
  ptag(el, ctx) {
    tag = el.dataset.v;
    rows.delete(ctx.project);
    return again(ctx);
  },
  psort(el, ctx) {
    sort = el.dataset.v;
    rows.delete(ctx.project);
    return again(ctx);
  },
  pmore(el, ctx) {
    rows.set(ctx.project, ctx.data.items.length + ctx.data.page);
    return again(ctx);
  },
  postkind(el, ctx) {
    kind = el.dataset.v;
    ctx.redraw();
  },
  details(el, ctx) {
    const { id } = el.dataset;
    if (!opened.delete(id)) opened.add(id);
    ctx.redraw();
  },
  async startChat(el, ctx) {
    el.disabled = true;
    const done = await ctx.send('startChat', { project: ctx.project });
    if (done) chatOffers.delete(ctx.project);
    else el.disabled = false;
    ctx.redraw();
  },
  // the list is fetched again when Frank says the posts changed
  tried(el, ctx) {
    const { work, id, v } = el.dataset;
    if (work === 'look') showImage(el.dataset.src, el.dataset.title);
    if (work === 'copy') {
      copy(el.dataset.text);
      return;
    }
    return ctx.send('tried', { id, result: work ? 'opened' : v ?? null });
  },
};

export default {
  name: 'posts',
  also: ['calls', 'thread', 'votes'],
  load,
  view(ctx, data) {
    if (!data) return '';
    const list = data.items.map((item) => (item.call ? question(ctx, item.call, {}) : post(ctx, item.post))).join('');
    const none = tag === 'all' ? 'Nothing posted here yet. Write what you want done in the box above.' : 'Nothing of this kind here.';
    return `<div class="cols"><div class="cols-main">${box(ctx)}${chatOffers.has(ctx.project) ? `<p><button type="button" class="btn primary" data-act="startChat"${dis(ctx)}>Start a chat for this project</button></p>` : ''}${bar(data.counts)}
      ${data.problems.map((text) => `<p class="why-not">${esc(text)}</p>`).join('')}
      <ol class="qs feed">${list || `<li class="empty"><p>${none}</p></li>`}</ol>
      ${data.more ? `<button class="btn" data-act="pmore">Show more <span>${data.more}</span></button>` : ''}</div>
      <aside class="cols-side"><section>${head('TO LOOK AT', String(data.look.length))}<ul class="files">${data.look.map(lookRow).join('')}</ul></section></aside></div>`;
  },
  act: { ...calls.act, ...voting.act, ...act },
  submit: {
    ...calls.submit,
    async post(form, ctx) {
      const field = form.querySelector('input');
      const text = field.value;
      if (!text.trim() || ctx.down) return;
      const sent = await ctx.send('post', { project: ctx.project, kind, text });
      // a refused post keeps what he typed: `send` has shown why
      if (!sent) return;
      const now = document.getElementById(field.id);
      if (now?.value === text) {
        now.value = '';
        now.dispatchEvent(new Event('input', { bubbles: true }));
      }
      if (sent.offer === 'startChat') chatOffers.add(ctx.project);
      if (sent.why) toast(`Posted, but not sent: ${sent.why}`);
      tag = 'all';
      await again(ctx);
    },
  },
  keys: calls.keys,
};

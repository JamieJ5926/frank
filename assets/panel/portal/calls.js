import { ago, esc, pn, toast, openSheet } from './lib.js';
import { renderDoc } from './markdown.js';

// Text between backticks in a chat line shows as inline code, escaped first.
const withCode = (text) => esc(text).replace(/`([^`]+)`/g, '<code>$1</code>');

// A question for him: the card with its answers, and the answered line he can still undo.
// The markup is the mock-up's `question`. What he typed and what he ticked stay here until it is sent.

const KEYS = 'abc';
const drafts = new Map(); // question id -> what he typed
const ticks = new Map(); // question id -> the labels he ticked on a multi-select question, in tick order
const spans = new Map(); // question id -> { sendsAt, total }: how long the undo bar runs
let selected = null; // the marked question on Home, by id
let reading = null; // the question whose file the read sheet shows

document.addEventListener('input', (event) => {
  const id = event.target.dataset?.draft;
  if (id?.startsWith('q:')) drafts.set(id, event.target.value);
});

// A picture the page cannot load is named in one plain line in place of the figure.
const PICTURE_PROBLEM = 'Frank can’t show this picture.';
document.addEventListener('error', (event) => {
  const img = event.target;
  if (!(img instanceof HTMLImageElement) || !img.matches('.q-pic img')) return;
  const figure = img.closest('figure.q-pic');
  if (!figure) return;
  const gone = document.createElement('div');
  gone.className = 'q-pic';
  const line = document.createElement('p');
  line.className = 'sub';
  line.textContent = PICTURE_PROBLEM;
  gone.append(line);
  figure.replaceWith(gone);
}, true);

const card = (id) => [...document.querySelectorAll('.qs > .q')].find((el) => el.dataset.row === id);
const typed = (call) => drafts.get(call.id) ?? (call.problem ? call.answer ?? '' : '');
const whyDisabled = (down) => (down === 'offline'
  ? 'No connection to your Mac, so this can’t be sent yet.'
  : 'Frank is stopped, so this can’t be sent yet.');

// The bar shrinks over the time left when this page first saw the answer, so redrawing does not refill it.
const countdown = (call) => {
  const left = Math.max(0, call.sendsAt - Date.now());
  let span = spans.get(call.id);
  if (span?.sendsAt !== call.sendsAt) {
    span = { sendsAt: call.sendsAt, total: left };
    spans.set(call.id, span);
  }
  return `<span class="countdown" style="animation-duration:${span.total}ms;animation-delay:-${span.total - left}ms"></span>`;
};

const time = (ms) => new Date(ms).toLocaleTimeString('en-GB', { hour: '2-digit', minute: '2-digit' });
const secondsTo = (at) => Math.max(0, Math.ceil((at - Date.now()) / 1000));
const chatName = (to) => `the ${to ? `${String(to).replace(/ chat$/i, '')} ` : ''}chat`;
const step = (cls, mark, text) => `<p class="${cls}"><span aria-hidden="true">${mark}</span> ${text}</p>`;

/// What became of an answer, under it: the seconds left to undo it, sent and when, that the chat is answering, and
/// the chat's first words. `entry` is an answered call or post.
export const afterAnswer = (ctx, entry) => {
  let html = '';
  if (entry.state === 'sending') {
    const at = entry.sendsAt;
    html = at && at > Date.now()
      ? `<div class="sending">${step('now', '…', `Sending in <span data-sends="${at}">${secondsTo(at)}</span> s`)}<button class="btn" data-act="undo" data-q="${esc(entry.id)}" data-at="${at}"${ctx.down ? ' disabled' : ''}>Undo</button></div>${countdown(entry)}`
      : step('now', '…', 'Sending');
  } else if (entry.sentAt) {
    html = step('ok', '✓', `Sent to ${esc(chatName(entry.to))}, ${time(entry.sentAt)}`);
    if (entry.reply) html += `<blockquote class="said"><p class="msg-h"><b>${esc(chatName(entry.to).replace(/^the /, ''))}</b></p><p>${withCode(entry.reply)}</p></blockquote>`;
    else if (entry.answering) html += step('now', '…', 'It’s answering');
  } else if (entry.problem) {
    html = step('now', '!', `Saved to the inbox, not delivered to ${esc(chatName(entry.to))}: ${esc(entry.problem)}`);
  }
  return html ? `<div class="track" role="status">${html}</div>` : '';
};

// An answered question stays where he answered it, with what became of the answer.
const answeredLine = (ctx, call) => `<li class="q done" data-row="${esc(call.id)}"><div class="q-who">${pn(call.project)}<span>${esc(call.who)} asked</span></div>
    <p class="q-ask"><a href="#post/${esc(call.id)}">${esc(call.title)}</a></p><p class="chose">You answered: ${esc(call.answer)}</p>${afterAnswer(ctx, call)}</li>`;

// the seconds before an answer goes, counted down where they are shown
setInterval(() => {
  for (const el of document.querySelectorAll('[data-sends]')) el.textContent = secondsTo(Number(el.dataset.sends));
}, 1000);

// An answer that did not go: the question is open again, with the reason. A single answer has the same words to send
// again; a multi-select answer has its ticks in the card, so the card's own Send is how he sends it again.
const unsent = (ctx, call) => {
  if (ctx.down || !call.problem) return '';
  if (call.multi) return `<div class="sending why-not" role="status"><span><b>Not sent:</b> ${esc(call.problem)}</span></div>`;
  return call.answer
    ? `<div class="sending why-not" role="status"><span><b>Not sent:</b> ${esc(call.problem)}</span><button class="btn" data-act="answer" data-q="${esc(call.id)}" data-v="${esc(call.answer)}">Send again</button></div>`
    : '';
};

// The buttons of a question's choices: a, b, c keys, the suggested one marked, and ticks on a multi-select question.
const choices = (ctx, call) => {
  const id = esc(call.id);
  const dis = ctx.down ? ' disabled' : '';
  const ticked = ticks.get(call.id) ?? [];
  return call.options.map((option, n) => {
    const rec = option.label === call.suggested;
    const on = call.multi && ticked.includes(option.label);
    return `<button class="ans${rec ? ' rec' : ''}${call.multi ? ' tick' : ''}${on ? ' on' : ''}" data-act="${call.multi ? 'tick' : 'answer'}" data-q="${id}" data-v="${esc(option.label)}"${call.multi ? ` aria-pressed="${on}"` : ''}${dis}>
        ${KEYS[n] ? `<kbd>${KEYS[n]}</kbd>` : ''}<span>${esc(option.label)}${rec ? '<em>suggested</em>' : ''}</span></button>`;
  }).join('');
};

// With no reason, the choices' descriptions give one plain line under the question.
const reasonLine = (call) => {
  const notes = call.options.filter((option) => option.note).map((option) => `${option.label}: ${option.note}`).join(' · ');
  return call.why ? `<p class="q-why">${esc(call.why)}</p>` : notes ? `<p class="q-why">${esc(notes)}</p>` : '';
};

// The reply box under the choices. `box` is the input's id: the card and the read sheet each have their own.
const replyForm = (ctx, call, box) => {
  const id = esc(call.id);
  const dis = ctx.down ? ' disabled' : '';
  return `<form class="reply" data-form="answer" data-q="${id}"><label class="vh" for="${box}">Reply in your own words</label>
      <input id="${box}" data-draft="${id}" value="${esc(typed(call))}" placeholder="Or reply in your own words"${dis} autocomplete="off">
      <button class="btn"${dis}>Send</button></form>`;
};

// The line under the reply box: why it cannot go, or what refused it.
const stateLine = (ctx, call) => {
  const why = ctx.down ? whyDisabled(ctx.down) : call.problem;
  return unsent(ctx, call) || (why ? `<p class="why-not">${esc(why)}</p>` : '');
};

// A readable file beside the question: its name, its caption, and the button that opens it in the read sheet.
const readTile = (call) => `<div class="q-read"><p class="q-read-name">${esc(call.readName)}</p>${call.readCaption ? `<p class="q-read-cap">${esc(call.readCaption)}</p>` : ''}<button class="btn" data-act="open-read" data-q="${esc(call.id)}">Read</button></div>`;

/// One question, drawn in full. `opts.calls` is Home's whole list: every card is drawn in full, and the marked
/// one (the keys a, b, c, r act on it) carries `sel`. Its title is plain there. Without it the card is not marked
/// and its title links to the question's own page.
export const question = (ctx, call, opts = {}) => {
  if (call.state !== 'open') return answeredLine(ctx, call);
  const open = opts.calls?.filter((other) => other.state === 'open');
  const marked = open && (open.some((other) => other.id === selected) ? selected : open[0]?.id);
  const sel = call.id === marked;
  const id = esc(call.id);
  const caption = call.pictureCaption ?? '';
  const pictureProblem = call.pictureProblem ?? '';
  const pic = call.picture ? `<figure class="q-pic"><button data-act="image" data-src="${esc(call.picture)}" data-title="${esc(caption)}" aria-label="Look at the picture"><img src="${esc(call.picture)}" alt="${esc(caption)}"></button>
      ${caption || call.pictureLink ? `<figcaption>${esc(caption)}${call.pictureLink ? ` · <a href="${esc(call.pictureLink)}" target="_blank" rel="noopener">click through it</a>` : ''}</figcaption>` : ''}</figure>` : pictureProblem ? `<div class="q-pic"><p class="sub">${esc(pictureProblem)}</p></div>` : '';
  const side = call.read ? `<div class="q-side">${pic}${readTile(call)}</div>` : pic;
  return `<li class="q${sel ? ' sel' : ''}${call.picture || pictureProblem ? ' has-pic' : ''}${call.read ? ' has-read' : ''}" data-row="${id}">
    <div class="q-body"><div class="q-who">${pn(call.project)}<span>${esc(call.who)} asks</span><span>${esc(ago(call.at))}</span></div>
    <p class="q-ask">${opts.calls ? esc(call.title) : `<a href="#post/${id}">${esc(call.title)}</a>`}</p>${reasonLine(call)}
    <div class="answers" role="group" aria-label="Answers">${choices(ctx, call)}</div>
    ${replyForm(ctx, call, `r-${id}`)}
    ${stateLine(ctx, call)}</div>${side}</li>`;
};

// The question beside a read file: what he is asked and its choices, or what became of his answer.
const askPanel = (ctx, call) => {
  const head = `<div class="q-who">${pn(call.project)}<span>${esc(call.who)} asks</span></div><p class="q-ask">${esc(call.title)}</p>`;
  return call.state !== 'open'
    ? `${head}<p class="chose">You answered: ${esc(call.answer)}</p>${afterAnswer(ctx, call)}`
    : `${head}${reasonLine(call)}<div class="answers" role="group" aria-label="Answers">${choices(ctx, call)}</div>${replyForm(ctx, call, `r-sheet-${esc(call.id)}`)}${stateLine(ctx, call)}`;
};

// The file itself, by its kind. Markdown is read in after the sheet is drawn.
const fileHtml = (call) => {
  const url = esc(call.read);
  const name = esc(call.readName);
  switch (call.readKind) {
    case 'markdown': return '<p class="sub" role="status">Loading the file…</p>';
    case 'image': return `<img class="big-shot" src="${url}" alt="${name}">`;
    case 'pdf': return `<iframe class="read-frame" src="${url}" title="${name}"></iframe><p><a class="btn" href="${url}" target="_blank" rel="noopener">Open the PDF</a></p>`;
    case 'html': return `<iframe class="read-frame" sandbox src="${url}" title="${name}"></iframe><p><a class="btn" href="${url}" target="_blank" rel="noopener">Open the page</a></p>`;
    default: return `<p><a class="btn" href="${url}" target="_blank" rel="noopener">Open ${name}</a></p>`;
  }
};

// The read sheet: the file, and the question beside it (the question first on a phone).
const readSheet = (ctx, call) => `<div class="shot-h"><span class="v">${esc(call.readName)}</span><button class="btn" data-act="close">Close</button></div>
  <div class="read-grid"><div class="read-ask" id="read-ask-${esc(call.id)}">${askPanel(ctx, call)}</div>
  <div class="read-pane" id="read-doc-${esc(call.id)}">${fileHtml(call)}</div></div>`;

// Draws the question part of the read sheet again, from the call it shows.
const showAsk = (ctx, call) => {
  const box = document.getElementById(`read-ask-${call.id}`);
  if (box) box.innerHTML = askPanel(ctx, call);
};

// Fetches a Markdown file and draws it in the read sheet's pane with the report's own markup.
const loadMarkdown = async (call) => {
  const pane = () => document.getElementById(`read-doc-${call.id}`);
  try {
    const res = await fetch(call.read, { cache: 'no-store' });
    if (!res.ok) throw new Error(`Frank could not open ${call.readName} (${res.status}).`);
    const el = pane();
    if (el) el.innerHTML = `<article class="doc read-doc">${renderDoc(await res.text(), '')}</article>`;
  } catch (error) {
    const el = pane();
    if (el) el.innerHTML = `<p class="sub" role="alert">${esc(error.message)}</p>`;
  }
};

const openRead = (ctx, call) => {
  reading = call;
  openSheet(readSheet(ctx, call), `Read ${call.readName}`, true);
  if (call.readKind === 'markdown') loadMarkdown(call);
};

// While the read sheet is open, the answer's state is looked up every 1.5 s, up to 20 tries (about 30 s). A call still
// in the calls list is drawn as it is (a sending call runs its undo bar, an open one with a problem shows why it did not
// go). A chose post is drawn as sent only once it has sentAt: before that the inbox has not settled the line, so the
// sheet keeps what it shows and tries again. Once the sent state is drawn with the chat still answering, the lookups go
// on for the chat's first reply; otherwise they stop.
const refreshReading = async (ctx, id, tries = 0) => {
  if (!document.getElementById(`read-ask-${id}`)) return;
  const again = () => {
    if (tries < 20) setTimeout(() => refreshReading(ctx, id, tries + 1), 1500);
  };
  try {
    const { calls: list } = await ctx.get('calls', ctx.project ? { project: ctx.project } : {});
    const call = list.find((other) => other.id === id);
    if (call && (call.state !== 'open' || call.problem)) {
      showAsk(ctx, call);
      if (call.state === 'sending') again();
      return;
    }
    const { post } = await ctx.get('posts', { id }).catch(() => ({}));
    if (post?.kind === 'chose' && post.answer && (post.sentAt || post.problem)) {
      showAsk(ctx, { ...(reading?.id === id ? reading : {}), ...post, state: 'answered' });
      if (post.answering) again();
      return;
    }
  } catch (error) {
    toast(error.message);
    return;
  }
  again();
};

const answer = async (ctx, id, text, picks = []) => {
  if (ctx.down || (!text.trim() && !picks.length)) return;
  // a refused answer keeps what he typed and ticked: `send` has shown why
  const sent = await ctx.send('answer', { id, text, selected: picks });
  if (!sent) return;
  drafts.delete(id);
  // the read sheet of this question shows the answer and its undo bar, until it is sent
  if (reading?.id === id) {
    const said = text.trim() || picks.join(', ');
    showAsk(ctx, { ...reading, state: 'sending', answer: said, sendsAt: sent.sendsAt });
    setTimeout(() => refreshReading(ctx, id), Math.max(0, sent.sendsAt - Date.now()) + 1000);
  }
  // the mark moves to the next open card on the page, else the first one
  const cards = [...document.querySelectorAll('.qs > .q:not(.done)')];
  const at = cards.findIndex((el) => el.dataset.row === id);
  const next = (cards[at + 1] ?? cards.find((el) => el.dataset.row !== id))?.dataset.row ?? null;
  selected = next;
  document.querySelectorAll('.home .q.sel').forEach((el) => el.classList.remove('sel'));
  if (next) card(next)?.classList.add('sel');
  document.activeElement?.blur();
};

// A tick box on a multi-select question: pressing it ticks or unticks that label, in place, so the card keeps its place.
const tick = (el) => {
  const id = el.dataset.q;
  const label = el.dataset.v;
  const labels = ticks.get(id) ?? [];
  const on = labels.includes(label);
  ticks.set(id, on ? labels.filter((other) => other !== label) : [...labels, label]);
  el.classList.toggle('on', !on);
  el.setAttribute('aria-pressed', String(!on));
};

const undo = async (ctx, id) => {
  if (!await ctx.send('undo', { id })) return;
  toast('Undone. Nothing was sent.');
  if (reading?.id === id) showAsk(ctx, reading);
};

// Focusing or clicking inside a card on Home marks it, as j and k do for the next card.
const markCard = (event) => {
  const el = event.target.closest?.('.home .qs > .q[data-row]');
  if (!el || el.classList.contains('done') || el.classList.contains('sel')) return;
  selected = el.dataset.row;
  document.querySelectorAll('.home .q.sel').forEach((other) => other.classList.remove('sel'));
  el.classList.add('sel');
};
document.addEventListener('focusin', markCard);
document.addEventListener('click', markCard);

const pick = (n) => () => document.querySelectorAll('.q.sel .ans')[n]?.click();

const move = (by) => (ctx) => {
  const ids = [...document.querySelectorAll('.qs > .q:not(.done)')].map((el) => el.dataset.row);
  if (!ids.length) return;
  const at = ids.indexOf(document.querySelector('.q.sel')?.dataset.row);
  selected = ids[(at + by + ids.length) % ids.length];
  ctx.redraw();
  card(selected)?.scrollIntoView({ block: 'nearest' });
};

// The question a Read button names, from whichever page draws its card: Home's list of calls, a project's Posts rows
// (each item holds a call or a post), or the question's own page.
const callOf = (ctx, id) => {
  const data = ctx.data;
  if (!data) return null;
  const listed = data.calls?.find((other) => other.id === id);
  if (listed) return listed;
  if (data.call?.id === id) return data.call;
  return data.items?.find((item) => item.call?.id === id)?.call ?? null;
};

export default {
  name: 'calls',
  load: (ctx) => ctx.get('calls', ctx.project ? { project: ctx.project } : {}),
  view: (ctx, data) => `<ol class="qs">${data.calls.map((call) => question(ctx, call)).join('')}</ol>`,
  row: (ctx, call) => question(ctx, call),
  act: {
    answer: (el, ctx) => answer(ctx, el.dataset.q, el.dataset.v),
    tick: (el) => tick(el),
    undo: (el, ctx) => undo(ctx, el.dataset.q),
    'open-read': (el, ctx) => {
      const call = callOf(ctx, el.dataset.q);
      if (call) openRead(ctx, call);
    },
  },
  submit: {
    answer: (form, ctx) => answer(ctx, form.dataset.q, form.querySelector('[data-draft]').value, ticks.get(form.dataset.q) ?? []),
  },
  // The frame calls these only when he is not typing.
  keys: {
    a: pick(0),
    b: pick(1),
    c: pick(2),
    r: (ctx, event) => {
      const box = document.querySelector('.q.sel .reply input');
      if (!box) return;
      event.preventDefault();
      box.focus();
    },
    u: () => [...document.querySelectorAll('.q.done [data-act="undo"]')]
      .sort((one, other) => other.dataset.at - one.dataset.at)[0]?.click(),
    j: move(1),
    k: move(-1),
  },
};

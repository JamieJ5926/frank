import { esc, clock, colour, copy, toast, head, showImage } from './lib.js';

// Chat: read a chat, type into it, watch the reply come. Same markup as the mock-up. It draws two
// places: the Chat page (#chat/<key>) with the list of chats, and a project's Chat tab.

// What was read of each chat, by key: { turns: Map id -> turn, first, title, own, why, busy, broke, chats }.
const talks = new Map();
// Live rows that came while a chat was being read, by key; they are put on top of what was read.
const early = new Map();
// Chats he moved to a terminal tab from this page.
const inTerminal = new Set();
// Rounds and hand-overs he opened, by turn id: a redraw keeps them open. A turn holds at most one of them.
const openRounds = new Set();

const keyOf = (ctx) => ctx.project || 'main';
const onChatPage = () => location.hash.startsWith('#chat');

// What is said, in transcript order; then the reply being written; then his lines still waiting
// to be read. The page does not sort by time: canned or skewed times must not move a line.
const place = (turn) => (turn.live ? (turn.who === 'you' ? 2 : 1) : 0);
const inOrder = (talk) => [...talk.turns.values()].sort((a, b) => place(a) - place(b));

// A reply's `Try this:` lines: what it is, and Open for a link or page, Look for a picture, Copy for a command.
const tryRow = (t) => {
  const button = t.picture ? `<button class="btn" data-act="tryLook" data-src="${esc(t.picture)}" data-title="${esc(t.what)}">Look</button>`
    : t.link?.startsWith('#') ? `<a class="btn" href="${esc(t.link)}">Open</a>`
    : t.link ? `<a class="btn" href="${esc(t.link)}" target="_blank" rel="noopener">Open</a>`
      : t.copy ? `<button class="btn" data-act="tryCopy" data-text="${esc(t.copy)}">Copy</button>` : '';
  return `<li class="msg-try"><span class="msg-try-t"><span class="v">${esc(t.what)}</span>${t.copy ? `<span class="sub">${esc(t.copy)}</span>` : ''}</span>${button}</li>`;
};

// Text between backticks in a chat line shows as inline code, escaped first.
const withCode = (text) => esc(text).replace(/`([^`]+)`/g, '<code>$1</code>');

// A round Frank starts on its own: one dim line that opens to the round's full text.
const roundRow = (turn) => `<li class="msg-round sub" data-row="${esc(turn.id)}"><details${openRounds.has(turn.id) ? ' open' : ''}><summary data-act="round">${esc(turn.text)}</summary><p>${withCode(turn.round)}</p></details></li>`;

// The hand-over that ends a round's reply: one dim line that opens to its text.
const handRow = (id, part) => `<details class="msg-hand"${openRounds.has(id) ? ' open' : ''}><summary class="sub" data-act="round">${esc(part.line)}</summary><p>${withCode(part.full)}</p></details>`;
const handOf = (turn) => turn?.parts?.find((part) => part.line)?.full;
// A reply's words: its text, or its parts in order when it holds a hand-over.
const wordsOf = (turn) => (turn.parts
  ? turn.parts.map((part) => (part.line ? handRow(turn.id, part) : `<p>${withCode(part.text)}</p>`)).join('')
  : turn.text ? `<p>${withCode(turn.text)}</p>` : '');

const message = (turn) => {
  if (turn.round) return roundRow(turn);
  const note = turn.live ? (turn.who === 'you' ? 'waiting for Frank to read it' : 'writing') : turn.at ? clock(turn.at) : '';
  const asked = turn.question ? `<div class="sub" data-question>${esc(turn.question)}</div>` : '';
  const tries = turn.tries?.length ? `<ul class="msg-tries">${turn.tries.map(tryRow).join('')}</ul>` : '';
  return `<li class="msg ${turn.who === 'you' ? 'you' : 'frank'}" data-row="${esc(turn.id)}"><span class="msg-h"><b>${esc(turn.who)}</b> <span data-when>${esc(note)}</span></span>${asked}${wordsOf(turn)}${tries}</li>`;
};

const footText = (talk) => {
  if (talk.busy) return 'Frank is working on it.';
  return talk.broke ? 'The last answer broke off. Send your message again to go on.' : '';
};

const log = (key, talk) => `<ol class="log" data-log="${esc(key)}">${talk.first ? '<li class="sub" data-earlier><button class="btn" data-act="earlier">Show earlier</button></li>' : ''}${inOrder(talk).map(message).join('')}</ol>
      <p class="sub" data-foot aria-live="polite">${esc(footText(talk))}</p>`;

export function composer(ctx, project) {
  const key = project || 'main';
  const title = talks.get(key)?.title || (key === 'main' ? 'Main chat' : key);
  if (inTerminal.has(key)) {
    return `<div class="composer away"><p><span class="v">This chat is open in a terminal tab</span> on your Mac. Type there, or bring it back.</p>
        <button class="btn primary" data-act="back" data-chat="${esc(key)}">Bring it back here</button></div>`;
  }
  const off = ctx.down ? ' disabled' : '';
  return `<form class="composer" data-form="say" data-chat="${esc(key)}"><label class="vh" for="say-${esc(key)}">Message ${esc(title)}</label>
      <input id="say-${esc(key)}" name="text" data-draft="chat-${esc(key)}" placeholder="${ctx.down ? 'Frank is stopped' : `Message ${esc(title)}`}" autocomplete="off"${off}>
      <button class="btn primary"${off}>Send</button></form>`;
}

const buttons = (ctx, key, talk) => {
  const off = ctx.down ? ' disabled' : '';
  const stop = `<button class="btn" data-act="stopTurn" data-chat="${esc(key)}"${talk.busy ? '' : ' hidden'}${off}>Stop it</button>`;
  const term = inTerminal.has(key) ? '' : `<button class="btn" data-act="term" data-chat="${esc(key)}"${off}>Move to terminal</button>`;
  return stop + term;
};

const startLabel = 'Start a chat for this project';
const toMain = (ctx, key, talk) => (talk.own === false
  ? `<p class="sub">This project has no chat of its own yet. This is the Main chat.</p><p><button class="btn primary" data-act="startChat" data-chat="${esc(key)}"${ctx.down ? ' disabled' : ''}>${startLabel}</button></p>`
  : '');

const body = (ctx, key, talk) => (talk.why
  ? `<div class="empty"><p>${esc(talk.why)}</p>${talk.offer === 'startChat' ? `<form class="reply" data-form="startChat" style="flex-wrap:wrap" data-chat="${esc(key)}"><input name="text" data-draft="startChat-${esc(key)}" placeholder="Type a line" autocomplete="off" style="flex:1 1 10rem;min-width:0"${ctx.down ? ' disabled' : ''}><button class="btn primary" style="flex:1 1 auto"${ctx.down ? ' disabled' : ''}>${startLabel}</button></form>` : ''}</div>`
  : `${toMain(ctx, key, talk)}${log(key, talk)}${composer(ctx, key)}`);

const load = async (ctx) => {
  const key = keyOf(ctx);
  const waiting = [];
  early.set(key, waiting);
  try {
    const [data, calls, agents] = await Promise.all([
      ctx.get('chat', { project: key }),
      ctx.get('calls', key === 'main' ? {} : { project: key }).catch(() => null),
      ctx.get('agents', key === 'main' ? {} : { project: key }).catch(() => null),
    ]);
    const before = talks.get(key);
    const talk = {
      ...data,
      calls: calls?.calls ?? null,
      agents: agents?.agents ?? null,
      hasPlan: before?.hasPlan ?? false,
      turns: new Map(data.turns.map((turn) => [turn.id, turn])),
      busy: data.state?.busy ?? false,
      broke: data.state?.broke ?? false,
    };
    keepEarlier(talk, before);
    keepOpen(before?.turns.get(`${key}/live`), talk);
    for (const [set, gone] of waiting) take(key, talk, set, gone);
    talks.set(key, talk);
    if (key !== 'main' && onChatPage()) {
      ctx.get('plan', { project: key }).then((plan) => {
        const hasPlan = Boolean(plan?.files?.length);
        if (talks.get(key) !== talk || talk.hasPlan === hasPlan) return;
        talk.hasPlan = hasPlan;
        ctx.redraw();
      }).catch(() => {});
    }
    return data;
  } finally {
    if (early.get(key) === waiting) early.delete(key);
  }
};

// The chat registry can land just after startChat answers: refetch until the new own chat shows.
const refreshStarted = async (ctx, project) => {
  for (let attempt = 0; attempt < 8; attempt += 1) {
    await load(ctx);
    const talk = talks.get(project);
    if (talk && !talk.why && (project === 'main' || talk.own !== false)) break;
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  ctx.redraw();
};

const startProjectChat = (ctx, project, text) => ctx.send('startChat', text ? { project, text } : { project });

const chatList = (key, talk) => `<nav class="chatlist" aria-label="Chats">${talk.chats.map((c) => `<a href="#chat/${esc(c.key)}" aria-current="${c.key === key}" style="--p:${esc(colour(c))}"><span class="cl-t">${esc(c.title)}</span>
        ${inTerminal.has(c.key) ? '<span class="sub">in terminal</span>' : c.waiting ? `<span class="warn">${esc(c.waiting)}?</span>` : c.busy ? '<span class="sub">working</span>' : ''}</a>`).join('')}</nav>`;

const page = (ctx, key, talk) => {
  const tint = colour(talk.chats.find((c) => c.key === key));
  if (!onChatPage()) {
    const who = key === 'main' || talk.own === false ? 'Your chat with Frank' : `Your chat with the ${esc(talk.title || key)} agent`;
    return `<div class="chat-tab"><div class="chat-tools"><span class="sub">${who}</span>${talk.why ? '' : buttons(ctx, key, talk)}</div><div class="chatbox">${body(ctx, key, talk)}</div></div>`;
  }
  const plan = talk.hasPlan ? `<a class="more" href="#project/${encodeURIComponent(key)}/plan">plan and files →</a> ` : '';
  const about = key === 'main' ? '<span class="sub">your own chat with Frank</span>'
    : `${plan}<a class="more" href="#project/${encodeURIComponent(key)}/posts">posts →</a>`;
  return `<div class="chat">${chatList(key, talk)}<section class="thread" style="--p:${esc(tint)}">
      <div class="thread-h"><h1>${esc(talk.title || 'Chat')}</h1>${about}<span class="grow"></span>${talk.why ? '' : buttons(ctx, key, talk)}</div>
      ${body(ctx, key, talk)}</section></div>`;
};

// ---------- keeping the end in view ----------

const logOf = (key) => document.querySelector(`[data-log="${CSS.escape(key)}"]`);
// On a phone the log is not a box of its own: the page scrolls.
const scroller = (box) => (getComputedStyle(box).overflowY === 'visible' ? document.scrollingElement : box);
const atEnd = (box) => {
  const s = scroller(box);
  return s.scrollHeight - s.scrollTop - s.clientHeight < 48;
};
const toEnd = (box) => {
  const s = scroller(box);
  s.scrollTop = s.scrollHeight;
};
const element = (markup) => {
  const holder = document.createElement('template');
  holder.innerHTML = markup.trim();
  return holder.content.firstElementChild;
};
const rowIn = (box, id) => box.querySelector(`[data-row="${CSS.escape(id)}"]`);

// Puts the changed turns in their places. A turn that did not change keeps its element, so a selection
// in the text above a growing reply stays.
function patchLog(box, talk, changed) {
  const turns = inOrder(talk);
  for (let i = turns.length - 1; i >= 0; i -= 1) {
    const turn = turns[i];
    if (!changed.has(turn.id)) continue;
    const old = rowIn(box, turn.id);
    if (old) {
      old.replaceWith(element(message(turn)));
      continue;
    }
    const next = turns[i + 1] && rowIn(box, turns[i + 1].id);
    box.insertBefore(element(message(turn)), next || null);
  }
}

// Takes live rows into the talk, and says which turns changed and which left. Only a reply that is
// finished or a line that was read leaves; older turns the server no longer sends stay.
function take(key, talk, set, gone) {
  const live = talk.turns.get(`${key}/live`);
  const changed = new Set();
  const left = new Set(gone.filter((id) => talk.turns.get(id)?.live));
  const state = set[`${key}/state`];
  if (state) {
    talk.busy = state.busy;
    talk.broke = state.broke;
  }
  const came = Object.entries(set).filter(([id]) => id.startsWith(`${key}/`) && id !== `${key}/state`);
  // The page may have read a live turn that this stream never sent, so nobody will say it is gone.
  for (const turn of talk.turns.values()) {
    const over = state && !state.busy;
    const said = came.some(([, row]) => !row.live && row.who === turn.who && (turn.who !== 'you' || row.text === turn.text));
    if (turn.live && !set[turn.id] && (over || said)) left.add(turn.id);
  }
  for (const id of left) talk.turns.delete(id);
  for (const [id, row] of came) {
    const had = talk.turns.get(id);
    // A hand-over can end a reply whose own words stay as they were, so its parts count too.
    if (had?.text === row.text && JSON.stringify(had.parts) === JSON.stringify(row.parts)) continue;
    talk.turns.set(id, row);
    changed.add(id);
  }
  keepOpen(live, talk);
  return { changed, left };
}

// A reply gets a new id when it is finished. A hand-over he opened while it was being written stays open
// under that id, and the next reply being written starts shut.
function keepOpen(live, talk) {
  const hand = handOf(live);
  if (!hand || !openRounds.has(live.id) || handOf(talk.turns.get(live.id)) === hand) return;
  openRounds.delete(live.id);
  const said = [...talk.turns.values()].reverse().find((turn) => !turn.live && handOf(turn) === hand);
  if (said) openRounds.add(said.id);
}

// What was read before the newest part, when the two meet: "Show earlier" is not undone by a reload.
// Both maps are in transcript order, so what came before the first shared turn is the older part.
function keepEarlier(talk, before) {
  if (!before) return;
  const old = [...before.turns];
  const shared = old.findIndex(([id]) => talk.turns.has(id));
  if (shared < 1) return;
  const older = old.slice(0, shared).filter(([id, turn]) => !turn.live && !talk.turns.has(id));
  if (!older.length) return;
  talk.turns = new Map([...older, ...talk.turns]);
  talk.first = Math.min(talk.first, before.first);
}

// What this chat has running and the questions it has open: the agents at work on its project (for the main chat,
// those in no project), this chat itself while it works, and the open questions that belong to it.
const OVER = ['done', 'failed', 'stopped'];
export function column(ctx, data) {
  const key = keyOf(ctx);
  const talk = talks.get(key) ?? {};
  const main = key === 'main';
  const busy = talk.busy ?? talk.chats?.find((c) => c.key === key)?.busy ?? data?.state?.busy ?? false;
  const known = talk.agents ?? null;
  const running = Array.isArray(known)
    ? known.filter((a) => !OVER.includes(a.state) && (main ? !a.project : a.project === key))
    : [];
  const rows = [];
  if (busy) rows.push('<li><span class="v">This chat</span><span class="sub">working on your last message</span></li>');
  for (const a of running) {
    rows.push(`<li><a href="#agents/${encodeURIComponent(a.id)}"><span class="v">${esc(a.job)}</span><span class="sub">${esc(a.name)} · ${esc(a.doing)}</span></a></li>`);
  }
  const parts = [];
  if (rows.length) parts.push(`<section>${head('RUNNING NOW', String(rows.length))}<ul class="now">${rows.join('')}</ul></section>`);
  const calls = talk.calls ?? null;
  if (Array.isArray(calls)) {
    const open = calls.filter((c) => c.state === 'open' && (main ? !c.project : c.project === key));
    if (open.length) {
      parts.push(`<section>${head('OPEN QUESTIONS', String(open.length))}<ul class="now">${open.map((c) => `<li><a href="#post/${esc(c.id)}"><span class="v">${esc(c.title)}</span>${c.who ? `<span class="sub">${esc(c.who)}</span>` : ''}</a></li>`).join('')}</ul></section>`);
    }
  }
  return parts.join('');
}

export default {
  name: 'chat',
  show: (ctx) => [`chat:${keyOf(ctx)}`],
  also: ['plan'],
  load,
  column,
  view: (ctx) => {
    const key = keyOf(ctx);
    const talk = talks.get(key);
    if (!talk) return '';
    // A chat opens at its end. After that the frame keeps the place.
    if (!logOf(key)) {
      requestAnimationFrame(() => {
        const box = logOf(key);
        if (box) toEnd(box);
      });
    }
    return page(ctx, key, talk);
  },
  row: (ctx, turn) => message(turn),

  // Live turns, `<key>/<turn>`.
  rows(ctx, set, gone) {
    const key = keyOf(ctx);
    early.get(key)?.push([set, gone]);
    const talk = talks.get(key);
    if (!talk) return;
    const { changed, left } = take(key, talk, set, gone);
    const box = logOf(key);
    if (!box) return;
    const follow = atEnd(box);
    for (const id of left) rowIn(box, id)?.remove();
    patchLog(box, talk, changed);
    const foot = box.parentElement.querySelector('[data-foot]');
    if (foot && foot.textContent !== footText(talk)) foot.textContent = footText(talk);
    const stop = document.querySelector(`[data-act="stopTurn"][data-chat="${CSS.escape(key)}"]`);
    if (stop) stop.hidden = !talk.busy;
    if (follow) toEnd(box);
  },

  act: {
    async earlier(el, ctx) {
      const key = keyOf(ctx);
      const talk = talks.get(key);
      const box = logOf(key);
      el.disabled = true;
      try {
        const data = await ctx.get('chat', { project: key, before: talk.first });
        const s = scroller(box);
        const below = s.scrollHeight - s.scrollTop;
        const older = data.turns.filter((turn) => !talk.turns.has(turn.id));
        talk.turns = new Map([...older.map((turn) => [turn.id, turn]), ...talk.turns]);
        talk.first = data.first;
        patchLog(box, talk, new Set(data.turns.map((turn) => turn.id)));
        const button = box.querySelector('[data-earlier]');
        if (talk.first) box.prepend(button);
        else button.remove();
        s.scrollTop = s.scrollHeight - below;
      } catch (error) {
        toast(error.message);
      } finally {
        el.disabled = false;
      }
    },
    async term(el, ctx) {
      const key = el.dataset.chat;
      const done = await ctx.send('openTab', { project: key });
      if (done?.opened) {
        inTerminal.add(key);
        ctx.redraw();
        toast('Opened in a terminal tab');
      } else if (done?.command) {
        // No terminal program is set: the toast shows the command, ready to paste.
        copy(done.command);
      }
    },
    back(el, ctx) {
      inTerminal.delete(el.dataset.chat);
      ctx.redraw();
      toast('Back in the browser');
    },
    // The click opens or shuts the line itself, after this.
    round(el) {
      const id = el.closest('[data-row]').dataset.row;
      if (el.parentElement.open) openRounds.delete(id);
      else openRounds.add(id);
    },
    stopTurn: (el, ctx) => ctx.send('stopTurn', { project: el.dataset.chat }),
    async startChat(el, ctx) {
      el.disabled = true;
      const done = await startProjectChat(ctx, el.dataset.chat || keyOf(ctx), '');
      if (done) await refreshStarted(ctx, el.dataset.chat || keyOf(ctx));
      el.disabled = false;
    },
    tryLook: (el) => showImage(el.dataset.src, el.dataset.title),
    tryCopy: (el) => copy(el.dataset.text),
  },

  submit: {
    async startChat(form, ctx) {
      const input = form.elements.text;
      const text = input.value.trim();
      const key = form.dataset.chat || keyOf(ctx);
      const button = form.querySelector('button');
      if (button) button.disabled = true;
      const done = await startProjectChat(ctx, key, text);
      if (!done) {
        if (button) button.disabled = false;
        return;
      }
      if (input.value.trim() === text) {
        input.value = '';
        input.dispatchEvent(new Event('input', { bubbles: true }));
      }
      await refreshStarted(ctx, key);
    },
    async say(form, ctx) {
      const input = form.elements.text;
      const text = input.value.trim();
      if (!text) return;
      const key = form.dataset.chat;
      if (!(await ctx.send('say', { project: key, text }))) return;
      if (input.value.trim() === text) {
        input.value = '';
        // The page keeps what is typed by listening to the box.
        input.dispatchEvent(new Event('input', { bubbles: true }));
      }
      const box = logOf(key);
      if (box) toEnd(box);
    },
  },
};

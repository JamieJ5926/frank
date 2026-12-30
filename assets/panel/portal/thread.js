// One post and the replies under it. A reply goes to the project's chat; the answer comes back under it.
// comments, commentForm and the handlers are also used by the research page.
import { esc, clock, head, toast } from './lib.js';
import calls, { question } from './calls.js';
import posts, { full } from './posts.js';

const folded = new Set(); // comment ids he closed
let replyTo = null; // the comment whose reply box is open
const offers = new Map(); // post/parent/part key -> a reply that needs a chat started first
const offerKey = (post, parent, part) => `${post}|${parent || ''}|${part || ''}`;

const total = (list) => list.reduce((n, c) => n + 1 + total(c.replies), 0);
const boxId = (post, parent, part) => `c-${post}-${parent || ''}-${part || ''}`;
const dis = (ctx) => (ctx.down ? ' disabled' : '');

const STATE = { sent: 'sending', waiting: 'waiting for an answer' };
const offerButton = (ctx, post, parent, part, text = '') => {
  const key = offerKey(post, parent, part);
  return offers.has(key) ? `<p><button type="button" class="btn primary" data-act="startChat" data-offer="${esc(key)}" data-text="${esc(text)}"${dis(ctx)}>Start a chat for this project</button></p>` : '';
};

function stateLine(ctx, c) {
  if (c.who !== 'you' || c.state !== 'failed') return '';
  return `<p class="why-not">This got no answer. <button class="link" data-act="resend" data-post="${esc(c.post)}" data-parent="${esc(c.parent || '')}" data-part="${esc(c.part || '')}" data-text="${esc(c.text)}"${dis(ctx)}>Send again</button></p>${offerButton(ctx, c.post, c.parent, c.part, c.text)}`;
}

function comment(ctx, post, c) {
  const shut = folded.has(c.id);
  const more = shut && c.replies.length ? ` <span>· ${total(c.replies)} more</span>` : '';
  const state = c.who === 'you' && STATE[c.state] ? ` <span>· ${STATE[c.state]}</span>` : '';
  const answer = replyTo === c.id ? commentForm(ctx, post, c.id, null)
    : `<button class="link c-r" data-act="replyto" data-id="${esc(c.id)}" data-box="${esc(boxId(post.id, c.id))}"${dis(ctx)}>Reply</button>`;
  return `<li class="c${c.who === 'you' ? ' mine' : ''}" data-row="${esc(c.id)}"><button class="c-h" data-act="fold" data-id="${esc(c.id)}" aria-expanded="${!shut}"><span class="fold">${shut ? '[+]' : '[–]'}</span> <b>${esc(c.who)}</b> <span>${clock(c.at)}</span>${state}${more}</button>
    ${shut ? '' : `<p class="c-t">${esc(c.text)}</p>${stateLine(ctx, c)}${answer}
    ${c.replies.length ? `<ul>${c.replies.map((r) => comment(ctx, post, r)).join('')}</ul>` : ''}`}</li>`;
}

// the comments of one paragraph, or with no part those of the whole post
export function comments(ctx, post, list, part = null) {
  return list.filter((c) => (c.part || null) === (part || null)).map((c) => comment(ctx, post, c)).join('');
}

export function commentForm(ctx, post, parent = null, part = null) {
  const research = post.kind === 'research';
  const label = parent ? 'Reply' : part ? 'Comment on this paragraph' : post.kind === 'call' ? 'Ask something before you answer'
    : research ? 'Comment on the whole page' : 'Write a reply';
  const id = esc(boxId(post.id, parent, part));
  return `<form class="reply comment" data-form="reply" data-post="${esc(post.id)}" data-parent="${esc(parent || '')}" data-part="${esc(part || '')}"><label class="vh" for="${id}">${label}</label>
    <input id="${id}" data-draft="${id}" placeholder="${label}" autocomplete="off"${dis(ctx)}><button class="btn"${dis(ctx)}>Send</button>${research && !parent ? `<button class="btn" type="button" data-act="followup"${dis(ctx)}>Research this</button>` : ''}</form>${offerButton(ctx, post.id, parent, part)}`;
}

// the page keeps what is typed in a data-draft box, so a change made here has to tell it
function fill(box, text) {
  box.value = text;
  box.dispatchEvent(new Event('input', { bubbles: true }));
}

async function send(form, ctx, lead = '') {
  const box = form.querySelector('input');
  const typed = box.value;
  if (!typed.trim() || ctx.down) return;
  const { post, parent, part } = form.dataset;
  // the box is his again at once: the reply shows in the list while it is on its way
  fill(box, '');
  const sent = await ctx.send('reply', { post, parent: parent || null, part: part || null, text: lead + typed });
  const now = document.getElementById(box.id);
  if (!sent || sent.offer === 'startChat') {
    if (now && !now.value) fill(now, typed);
    if (sent?.offer === 'startChat') {
      offers.set(offerKey(post, parent, part), { post, parent, part, text: lead + typed, raw: typed, project: ctx.project });
    }
  } else if (parent && replyTo === parent && !now?.value) replyTo = null;
  if (sent?.why) toast(sent.why);
  ctx.redraw();
}

export default {
  name: 'thread',
  also: ['calls', 'posts', 'votes'],
  load: (ctx) => ctx.get('thread', { id: ctx.id }),
  view(ctx, data) {
    const post = data.post || { id: data.id, project: data.project, kind: 'call' };
    const chat = data.projectName ? `${esc(data.projectName)} chat` : 'Main chat';
    const back = data.projectName ? `<a href="#project/${esc(data.project)}/posts">← ${esc(data.projectName)} posts</a>` : '<a href="#home">← Home</a>';
    return `<div class="thread-page"><p class="back">${back}</p>
      ${data.call ? `<ol class="qs">${question(ctx, data.call, {})}</ol>` : full(ctx, post)}
      <section>${head('REPLIES', data.count ? String(data.count) : '')}${commentForm(ctx, post)}
      <p class="sub">Goes to the ${chat}; the answer comes back here.${data.call ? ' The question stays open.' : ''} <a href="#chat/${esc(data.projectName ? data.project : 'main')}">Open the chat</a></p>
      <ul class="comments">${comments(ctx, post, data.comments)}</ul></section></div>`;
  },
  act: {
    ...posts.act,
    fold(el, ctx) {
      const { id } = el.dataset;
      if (!folded.delete(id)) folded.add(id);
      ctx.redraw();
    },
    replyto(el, ctx) {
      const { id, box } = el.dataset;
      replyTo = id;
      ctx.redraw();
      document.getElementById(box)?.focus();
    },
    async resend(el, ctx) {
      const { post, parent, part, text } = el.dataset;
      el.disabled = true;
      const sent = await ctx.send('reply', { post, parent: parent || null, part: part || null, text });
      if (sent?.offer === 'startChat') {
        offers.set(offerKey(post, parent, part), { post, parent, part, text, raw: text, project: ctx.project });
      }
      if (sent?.why) toast(sent.why);
      ctx.redraw();
    },
    async startChat(el, ctx) {
      const key = el.dataset.offer;
      const held = offers.get(key);
      if (!held) return;
      el.disabled = true;
      const started = await ctx.send('startChat', { project: held.project || ctx.project });
      if (!started) {
        el.disabled = false;
        return;
      }
      const text = el.dataset.text || held.text;
      const sent = await ctx.send('reply', { post: held.post, parent: held.parent || null, part: held.part || null, text });
      if (sent && sent.offer !== 'startChat') {
        offers.delete(key);
        const box = document.getElementById(boxId(held.post, held.parent, held.part));
        if (box && box.value === held.raw) fill(box, '');
      }
      if (sent?.why) toast(sent.why);
      ctx.redraw();
    },
    followup: (el, ctx) => send(el.form, ctx, 'Research this: '),
  },
  submit: { ...calls.submit, reply: (form, ctx) => send(form, ctx) },
};

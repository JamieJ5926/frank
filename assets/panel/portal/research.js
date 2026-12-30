// Research: the list of pieces, and one piece with its comments on each paragraph. Same markup and class names as the mock-up.
import { esc, colour, count, head, pn, showImage } from './lib.js';
import { post } from './posts.js';
import voting, { votes } from './votes.js';
import thread, { comments, commentForm } from './thread.js';
import { plainOf, sameSite, parse, link } from './markdown.js';

const PAGE = 60; // rows per list page; Show more adds one more page
const FILES_SHOWN = 8;
const KIND = { research: 'research', mockup: 'mock-up', note: 'note' };

// the list's state: what he typed and picked
let words = '';
let topic = 'all';
let sort = 'new';
let scope = 'for-you';
let pickedProject = 'all'; // on #research
let shown = PAGE;
let typing = 0; // the 200 ms timer of the search box
let openPart = null; // { id, part } of the paragraph whose comment box is open
let parsed = null; // the last report parsed: { text, base, items }

const wordsOf = (s) => new Set(s.toLowerCase().match(/[\p{L}\p{N}]+/gu) ?? []);
// the share of common words: common words over the larger of the two counts
const share = (a, b) => {
  if (!a.size || !b.size) return 0;
  let common = 0;
  for (const w of a) if (b.has(w)) common += 1;
  return common / Math.max(a.size, b.size);
};
// an address the server sent: http(s), or a path from this site's root
const address = (url) => (/^https?:/i.test(url) || (url.startsWith('/') && !url.startsWith('//')) ? url : null);

// the report's blocks; a redraw of the same text reuses them
function parsedOf(text, base) {
  if (parsed?.text !== text || parsed.base !== base) parsed = { text, base, items: parse(text, base) };
  return parsed.items;
}

// the paragraph a comment with a changed part belongs to: the one whose words are most of its old words
function fit(part, candidates) {
  const cut = part.indexOf('\n');
  const heading = part.slice(0, cut);
  const old = wordsOf(part.slice(cut + 1));
  let best = null;
  for (const c of candidates) {
    const s = share(old, c.w);
    if (s < 0.6) continue;
    const same = c.b.heading === heading;
    if (!best || s > best.s || (s === best.s && same && !best.same)) best = { b: c.b, s, same };
  }
  return best?.b ?? null;
}

// the report's blocks, each with the comments on it; comments whose paragraph is gone come back in changed
function paragraphs(ctx, thing, tree, items) {
  const blocks = items.filter((b) => b.kind === 'block');
  const parts = new Set(blocks.map((b) => b.part));
  const unmatched = tree.filter((c) => c.part !== null && !parts.has(c.part));
  const candidates = unmatched.length ? blocks.map((b) => ({ b, w: wordsOf(b.plain) })) : [];
  const fitted = [];
  const changed = [];
  for (const c of unmatched) {
    const at = fit(c.part, candidates);
    if (at) fitted.push({ ...c, part: at.part });
    else changed.push(c);
  }
  const all = [...tree.filter((c) => c.part === null || parts.has(c.part)), ...fitted];
  const seen = new Set();
  const html = items.map((b) => {
    if (b.kind !== 'block') return b.html;
    const open = openPart?.id === thing.id && openPart.part === b.part;
    const here = seen.has(b.part) ? '' : comments(ctx, thing, all, b.part);
    seen.add(b.part);
    return `<div class="blk${open ? ' picked' : ''}" data-part="${esc(b.part)}">${b.html}<button class="blk-c" data-act="pick-blk" aria-label="Comment on this paragraph" title="Comment on this paragraph">+</button>${open ? commentForm(ctx, thing, null, b.part) : ''}${here.trim() ? `<ul class="comments">${here}</ul>` : ''}</div>`;
  }).join('');
  return { html, changed };
}

const shot = (g) => {
  const url = address(g.src);
  if (url === null) return esc(g.name);
  if (!sameSite(url)) return link(g.name, url);
  return `<button data-act="image" data-src="${esc(url)}" data-title="${esc(g.name)}" aria-label="Look at ${esc(g.name)}"><img src="${esc(url)}" alt="${esc(g.name)}" loading="lazy"></button>`;
};
const fileLink = (f) => {
  const url = address(f.href);
  return url === null ? esc(f.name) : link(f.name, url);
};

function pieceView(ctx, data) {
  const r = data.piece;
  const thing = { ...r, kind: 'research' }; // comments and the research button go by kind
  const proj = data.projects.find((p) => p.key === r.project);
  const name = proj?.name ?? r.project;
  const n = data.thread.count;
  const tree = data.thread.comments;
  let text = '';
  let changedComments = tree.filter((c) => c.part !== null); // an HTML page has no paragraphs
  if (r.text === null) {
    const page = r.files.find((f) => /\.html?$/i.test(f.name));
    const href = page ? address(page.href) : null;
    text = href === null ? '' : `<p><a class="btn" href="${esc(href)}" target="_blank" rel="noopener">Open the page</a></p>`;
  } else {
    const found = paragraphs(ctx, thing, tree, parsedOf(r.text, r.base));
    text = `<p class="sub rule-note">The full page as written. Press + beside a paragraph to comment on it.</p><div class="body">${found.html}</div>`;
    changedComments = found.changed;
  }
  const changed = changedComments.map((c) => `<div><blockquote>${esc(c.part.slice(c.part.indexOf('\n') + 1))}</blockquote><p class="sub">This part of the text has changed since.</p><ul class="comments">${comments(ctx, thing, [c], c.part)}</ul></div>`).join('');
  const whole = comments(ctx, thing, tree, null);
  const planLink = r.project ? ` · <a href="#project/${encodeURIComponent(r.project)}/plan">Plan</a>` : '';
  const jobLabel = `Job: ${esc(r.job?.name || r.job?.lane)}`;
  const jobLine = r.job ? `<p class="sub r-job">${r.job.link ? `<a href="${esc(r.job.link)}">${jobLabel}</a>` : `<span class="v">${jobLabel}</span>`}${r.job.goal ? ` · ${esc(r.job.goal)}` : ''}</p>` : '';
  return `<article class="doc" style="--p:${esc(colour(proj))}"><p class="back"><a href="#project/${encodeURIComponent(r.project)}/research">← ${esc(name)} research</a> · <a href="#research">all projects</a>${planLink}</p>
    <div class="q-who">${pn(r.project)}<span>${esc(r.date)}</span><span class="tag ${esc(r.kind)}">${KIND[r.kind]}</span>${r.topic ? `<span>${esc(r.topic)}</span>` : ''}</div>
    <h1>${esc(r.title)}</h1>${r.answer?.trim() ? `<p class="answer">${esc(r.answer)}</p>` : ''}
    ${jobLine}
    ${r.pictures.length ? `<div class="gallery">${r.pictures.map(shot).join('')}</div>` : ''}
    ${r.files.length ? `<div class="r-files"><p class="sub">Working notes and files</p><ul class="links">${r.files.slice(0, FILES_SHOWN).map((f) => `<li>${fileLink(f)}</li>`).join('')}</ul>${r.files.length > FILES_SHOWN ? `<details><summary>${r.files.length - FILES_SHOWN} more files</summary><ul class="links">${r.files.slice(FILES_SHOWN).map((f) => `<li>${fileLink(f)}</li>`).join('')}</ul></details>` : ''}</div>` : ''}
    <div class="post-foot">${votes(ctx, r)}<a class="replies" data-act="to-comments" href="#research/${encodeURIComponent(r.id)}">${n ? count(n, 'comment') : 'comment'}</a></div>
    ${text}
    <section id="comments">${head('COMMENTS', n ? String(n) : '')}${commentForm(ctx, thing)}
    <p class="sub">Goes to the ${esc(name)} chat; the answer or a follow-up comes back here.</p>
    ${changed}${whole ? `<ul class="comments">${whole}</ul>` : ''}</section></article>`;
}

function listView(ctx, data) {
  const { list, projects } = data;
  if (list.off) return '<div class="empty"><p>No notes folder is set. Set kb.dir or panel.notes in Frank’s settings and the reports show here.</p></div>';
  const byKey = new Map(projects.map((p) => [p.key, p]));
  const fixed = ctx.project;
  const tags = [`<button data-act="rproject" data-v="all" aria-pressed="${pickedProject === 'all'}">All projects</button>`,
    ...list.projects.map((k) => {
      const p = byKey.get(k);
      return `<button data-act="rproject" data-v="${esc(k)}" aria-pressed="${pickedProject === k}" style="color:${esc(colour(p))}">${esc(p?.name ?? k)}</button>`;
    })].join('');
  const rowOf = (r) => {
    const html = post(ctx, r);
    return r.audienceLabel ? html.replace('<div class="q-who">', `<div class="q-who"><span class="r-aud" data-aud="${esc(r.audience)}">${esc(r.audienceLabel)}</span>`) : html;
  };
  // the notes about the project itself come after the research, folded into one line
  const rows = list.pieces.filter((r) => !r.about).map(rowOf).join('');
  const notes = list.pieces.filter((r) => r.about);
  const folded = notes.length ? `<li class="about"><details><summary>${fixed || pickedProject !== 'all' ? 'About this project' : 'About the projects'} · ${count(notes.length, 'note')}</summary><ol class="posts">${notes.map(rowOf).join('')}</ol></details></li>` : '';
  return `<div class="research"><div class="r-bar"><label class="vh" for="rq">Search research</label><input id="rq" data-input="search" data-draft="research-search" value="${esc(words)}" placeholder="Search ${list.total} pieces of research" autocomplete="off">
    <label class="vh" for="rtopic">Topic</label><select id="rtopic" data-input="topic"><option value="all">Every topic</option>${list.topics.map((t) => `<option value="${esc(t)}"${topic === t ? ' selected' : ''}>${esc(t)}</option>`).join('')}</select>
    <div class="toggle" role="group" aria-label="Scope">${[['for-you', 'For you'], ['everything', 'Everything']].map(([k, l]) => `<button data-act="rscope" data-scope="${k}" aria-pressed="${scope === k}">${l}</button>`).join('')}</div>
    <div class="toggle" role="group" aria-label="Sort">${[['new', 'Newest'], ['useful', 'Most useful']].map(([k, l]) => `<button data-act="rsort" data-v="${k}" aria-pressed="${sort === k}">${l}</button>`).join('')}</div></div>
    ${fixed ? '' : `<div class="tags" role="group" aria-label="Project">${tags}</div>`}
    <p class="sub">${list.found} of ${list.total}${sort === 'useful' ? ' · your ▲ first, then most replies' : ''}${fixed ? ' · <a href="#research">search every project</a>' : ''}</p>
    <ol class="posts">${rows || (folded ? '' : '<li class="empty"><p>Nothing matches. Try fewer words, or all projects.</p></li>')}${folded}</ol>
    ${list.pieces.length < list.found ? '<p><button class="btn" data-act="more">Show more</button></p>' : ''}</div>`;
}

// the list's filters as the server takes them
function listParams(ctx) {
  const q = { count: String(shown), sort, scope };
  const project = ctx.project || (pickedProject === 'all' ? '' : pickedProject);
  if (project) q.project = project;
  if (words) q.q = words;
  if (topic !== 'all') q.topic = topic;
  return q;
}

// a paragraph's box closes once what was typed went; a box that failed keeps its text
async function closeIfSent(form, ctx, send) {
  const box = form.querySelector('input');
  const typed = box.value.trim() !== '';
  await send();
  const now = document.getElementById(box.id);
  if (typed && now && !now.value.trim() && openPart && openPart.part === form.dataset.part) {
    openPart = null;
    ctx.redraw();
  }
}

// the list or the piece; app.js drops a load that a newer one has overtaken
async function load(ctx) {
  if (ctx.id) {
    const [piece, talk, projects] = await Promise.all([ctx.get('research', { id: ctx.id }), ctx.get('thread', { id: ctx.id }), ctx.get('projects')]);
    return { piece, thread: talk, projects, project: piece.project };
  }
  // a Markdown file opened by its path: the piece it is, with its comments
  if (ctx.path) {
    const piece = await ctx.get('research', { path: ctx.path });
    const [talk, projects] = await Promise.all([ctx.get('thread', { id: piece.id }), ctx.get('projects')]);
    return { piece, thread: talk, projects, project: piece.project };
  }
  const [list, projects] = await Promise.all([ctx.get('research', listParams(ctx)), ctx.get('projects')]);
  // a chosen topic the list no longer has (another project) is dropped, and the list asked again
  if (!list.off && topic !== 'all' && !list.topics.includes(topic)) {
    topic = 'all';
    return load(ctx);
  }
  return { list, projects };
}

// A research post's right column: its headings to jump to, the pieces and pages it links to, and other posts on the
// same subject. The list has none, and a part with no data is left out.
export function column(ctx, data) {
  if (!(ctx.id || ctx.path) || !data?.piece) return '';
  const r = data.piece;
  const parts = [];
  const heads = r.headings ?? [];
  if (heads.length) {
    parts.push(`<section>${head('ON THIS PAGE', String(heads.length))}<ul class="col-jumps">${heads.map((h) => `<li class="lv${Math.min(6, h.level)}"><button class="link" data-act="rjump" data-to="${esc(h.id)}">${esc(plainOf(h.text))}</button></li>`).join('')}</ul></section>`);
  }
  const pageLinks = r.links ?? [];
  if (pageLinks.length) {
    parts.push(`<section>${head('LINKED FROM THIS REPORT', String(pageLinks.length))}<ul class="now">${pageLinks.map((l) => `<li><a href="${esc(l.href)}"${l.kind === 'page' ? ' target="_blank" rel="noopener"' : ''}><span class="v">${esc(l.title)}</span>${l.sub ? `<span class="sub">${esc(l.sub)}</span>` : ''}</a></li>`).join('')}</ul></section>`);
  }
  const related = r.related ?? [];
  if (related.length) {
    const name = (key) => data.projects?.find((p) => p.key === key)?.name ?? key;
    parts.push(`<section>${head('SAME SUBJECT', r.topic ? esc(r.topic) : String(related.length))}<ul class="now">${related.map((p) => `<li><a href="#research/${encodeURIComponent(p.id)}"><span class="v">${esc(p.title)}</span><span class="sub">${esc(p.date)}${p.project ? ` · ${esc(name(p.project))}` : ''}</span></a></li>`).join('')}</ul></section>`);
  }
  return parts.join('');
}

export default {
  name: 'research',
  also: ['thread'],
  load,
  column,
  view: (ctx, data) => (ctx.id || ctx.path ? pieceView(ctx, data) : listView(ctx, data)),
  act: {
    ...thread.act,
    ...voting.act,
    rsort(el, ctx) {
      sort = el.dataset.v;
      shown = PAGE;
      ctx.reload();
    },
    rscope(el, ctx) {
      scope = el.dataset.scope;
      shown = PAGE;
      ctx.reload();
    },
    rproject(el, ctx) {
      pickedProject = el.dataset.v;
      shown = PAGE;
      ctx.reload();
    },
    more(el, ctx) {
      shown += PAGE;
      ctx.reload();
    },
    image(el) {
      showImage(el.dataset.src, el.dataset.title);
    },
    'to-comments'() {
      document.getElementById('comments').scrollIntoView();
    },
    rjump(el) {
      document.getElementById(el.dataset.to)?.scrollIntoView({ block: 'start' });
    },
    'pick-blk'(el, ctx) {
      const part = el.closest('.blk').dataset.part;
      const id = ctx.data.piece.id;
      const same = openPart?.id === id && openPart.part === part;
      openPart = same ? null : { id, part };
      ctx.redraw();
    },
    followup: (el, ctx) => closeIfSent(el.form, ctx, () => thread.act.followup(el, ctx)),
  },
  submit: { reply: (form, ctx) => closeIfSent(form, ctx, () => thread.submit.reply(form, ctx)) },
  input: {
    search(el, ctx) {
      clearTimeout(typing);
      typing = setTimeout(() => {
        words = el.value.trim();
        shown = PAGE;
        ctx.reload();
      }, 200);
    },
    topic(el, ctx) {
      topic = el.value;
      shown = PAGE;
      ctx.reload();
    },
  },
};

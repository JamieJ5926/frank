// The Runbooks tab: the playbooks a project's agents follow, read as steps, and "Run this".
import { esc, pn, toast } from './lib.js';

const open = new Map(); // "<project>/<name>" -> the book, once loaded; null while it is read
const sent = new Set(); // "<project>/<name>" asked for since the page opened
let arrived = ''; // "<project>/<name>" the address named when the page was last loaded

const FROM = { yours: 'yours', project: 'this project’s own', builtin: 'built in' };

// One line of text with `code` and **bold**, escaped first.
const inline = (text) => esc(text)
  .replace(/`([^`]+)`/g, '<code>$1</code>')
  .replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>');

// The book's markdown as headings, numbered and bulleted lists, paragraphs and code; all text escaped.
function steps(body) {
  const out = [];
  let list = null; // {tag, start, items}
  let para = [];
  let code = null;
  const flushPara = () => {
    if (para.length) out.push(`<p>${inline(para.join(' '))}</p>`);
    para = [];
  };
  const flush = () => {
    flushPara();
    if (list) out.push(`<${list.tag}${list.tag === 'ol' ? ` start="${list.start}"` : ''}>${list.items.map((x) => `<li>${x}</li>`).join('')}</${list.tag}>`);
    list = null;
  };
  for (const row of body.split('\n')) {
    if (code) {
      if (/^\s*(```|~~~)/.test(row)) {
        out.push(`<pre>${esc(code.join('\n'))}</pre>`);
        code = null;
      } else code.push(row);
      continue;
    }
    const heading = /^(#{1,6})\s+(.*)$/.exec(row);
    const item = /^(?:(\d+)[.)]|[-*])\s+(.*)$/.exec(row);
    if (/^\s*(```|~~~)/.test(row)) {
      flush();
      code = [];
    } else if (heading) {
      flush();
      const level = heading[1].length < 3 ? 3 : 4;
      out.push(`<h${level}>${inline(heading[2])}</h${level}>`);
    } else if (item) {
      flushPara();
      const tag = item[1] ? 'ol' : 'ul';
      if (list?.tag !== tag) {
        flush();
        list = { tag, start: Number(item[1] ?? 1), items: [] };
      }
      list.items.push(inline(item[2]));
    } else if (!row.trim()) {
      flushPara();
    } else if (list && /^\s/.test(row)) {
      list.items[list.items.length - 1] += `<br>${inline(row.trim())}`;
    } else {
      if (list) flush();
      para.push(row.trim());
    }
  }
  flush();
  if (code) out.push(`<pre>${esc(code.join('\n'))}</pre>`);
  return out.join('');
}

function bookView(project, book) {
  const key = `${project}/${book.name}`;
  const done = sent.has(key) ? `<p class="sub" role="status">The chat has it. <a href="#chat/${encodeURIComponent(project)}">Open the chat</a></p>` : '';
  return `<div class="book">
    <form data-form="runbook" data-name="${esc(book.name)}"><input name="note" type="text" data-draft="runbook:${esc(key)}" placeholder="What is it for? (optional)" aria-label="What is it for?"> <button class="btn" type="submit">Run this</button></form>
    ${done}
    <p><button class="btn" data-act="copy" data-text="${esc(`open '${book.path.replaceAll("'", "'\\''")}'`)}">Copy the command that opens it</button></p>
    <div class="body">${steps(book.body)}</div>
    <details><summary>The file</summary><p class="sub">${esc(book.path)}</p><pre>${esc(book.file)}</pre></details>
  </div>`;
}

function row(project, b) {
  const key = `${project}/${b.name}`;
  const shown = open.has(key);
  const book = open.get(key);
  const here = arrived === key ? ' data-here' : '';
  return `<li data-row="${esc(b.name)}"${here}><button data-act="book" data-name="${esc(b.name)}" aria-expanded="${shown}"><span class="v">${shown ? '[–]' : '[+]'} ${esc(b.name)}</span><span class="sub">${inline(b.about)} · ${FROM[b.origin] ?? esc(b.origin)}</span></button>${
    shown ? (book ? bookView(project, book) : '<div class="book"><p class="sub">Reading…</p></div>') : ''}</li>`;
}

export default {
  name: 'runbooks',
  // an address with a runbook's name opens it, once, when the page is first loaded for that address
  async load(ctx) {
    const key = ctx.id ? `${ctx.project}/${ctx.id}` : '';
    const first = key !== arrived;
    arrived = key;
    const data = await ctx.get('runbooks', { project: ctx.project });
    if (!key || !first || data.notice) return data;
    try {
      open.set(key, await ctx.get('runbooks', { project: ctx.project, id: ctx.id }));
    } catch {
      return { ...data, missing: ctx.id };
    }
    return data;
  },
  view: (ctx, data) => {
    if (data.notice) return `<div class="books-tab"><p class="sub">${esc(data.notice)}</p></div>`;
    const own = data.books.some((b) => b.origin === 'project');
    return `<div class="books-tab"><p class="sub">How work is done in ${pn(ctx.project, false)}. These are the files agents read.${
      own ? '' : ' This project has no runbooks of its own, so these are the ones every project gets. A project keeps its own in .frank/playbooks by default; they load when the project is trusted.'}</p>${
      data.missing ? `<p class="sub">Frank has no runbook called ${esc(data.missing)} in this project.</p>` : ''}
      <ul class="books">${data.books.map((b) => row(ctx.project, b)).join('')}</ul></div>`;
  },
  act: {
    async book(el, ctx) {
      const { project } = ctx;
      const name = el.dataset.name;
      const key = `${project}/${name}`;
      if (open.has(key)) {
        open.delete(key);
        ctx.redraw();
        return;
      }
      open.set(key, null);
      ctx.redraw();
      try {
        const book = await ctx.get('runbooks', { project, id: name });
        if (open.has(key)) open.set(key, book);
      } catch (e) {
        open.delete(key);
        toast(e.message);
      }
      ctx.redraw();
    },
  },
  submit: {
    async runbook(form, ctx) {
      const { project } = ctx;
      const name = form.dataset.name;
      const box = form.elements.note;
      const note = box.value.trim();
      const text = `Run the ${name} playbook.${note ? ` It is for: ${note}` : ''}`;
      if (!await ctx.send('say', { project, text })) return;
      box.value = '';
      box.dispatchEvent(new Event('input', { bubbles: true }));
      sent.add(`${project}/${name}`);
      ctx.redraw();
    },
  },
};

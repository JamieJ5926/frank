import { esc } from './lib.js';

const SCHEME = /^[a-z][a-z0-9+.-]*:/i;
const RULE = /^ {0,3}([-*_])( *\1){2,} *$/;
const FENCE = /^\s*(`{3,}|~{3,})/;
const HEAD = /^(#{1,6}) (.*)/;
const LIST = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/;
const SEPARATOR = /^\s*\|(?=[\s|:-]*-)[\s|:-]*$/;
const INLINE = /!\[([^\]]*)\]\(((?:[^()\s]|\([^()\s]*\))+)\)|\[([^\]]+)\]\(((?:[^()\s]|\([^()\s]*\))+)\)|\[\[([^\]|]+)(?:\|([^\]]+))?\]\]|`([^`]+)`|\*\*([^*]+)\*\*|(?<![\w/.])(https?:\/\/[^\s)<]+)/g;

export const plainOf = (src) => src
  .replace(/!\[([^\]]*)\]\((?:[^()\s]|\([^()\s]*\))+\)/g, '$1')
  .replace(/\[\[([^\]|]+)(?:\|([^\]]+))?\]\]/g, (m, a, b) => b || a)
  .replace(/\[([^\]]*)\]\((?:[^()\s]|\([^()\s]*\))+\)/g, '$1')
  .replace(/[`*|\\#>~]/g, ' ')
  .replace(/\s+/g, ' ')
  .trim();

export const sameSite = (url) => {
  try { return new URL(url, location.href).origin === location.origin; } catch { return false; }
};

// a link or picture a report writes: http(s), or a file under the piece's folder.
// A post (base === null) links only http(s) in a new tab and # fragments in place; any other link shows its text.
function reportHref(url, base) {
  if (/^https?:/i.test(url)) return url;
  if (base === null) return url.startsWith('#') ? url : null;
  if (SCHEME.test(url)) return null;
  if (url.startsWith('//')) return null;
  const path = url.replace(/#.*$/, '').replace(/:\d+(:\d+)?$/, '');
  return base + path.replace(/^\/+/, '').split('/').map(encodeURIComponent).join('/');
}
const anchor = (labelHtml, url) => `<a href="${esc(url)}"${url.startsWith('#') ? '' : ' target="_blank" rel="noopener"'}>${labelHtml}</a>`;
export const link = (label, url) => (url === null ? esc(label) : anchor(esc(label), url));
const markdownLink = (label, url) => (url === null ? esc(label) : anchor(esc(label).replace(/`([^`]+)`/g, '<code>$1</code>'), url));
// a picture loads only from this site; another host's picture is a link
function picture(label, url) {
  if (url === null) return esc(label);
  if (!sameSite(url)) return link(label, url);
  return `<img src="${esc(url)}" alt="${esc(label)}" loading="lazy">`;
}

function inline(raw, base, textOnly = false) {
  let out = '';
  let at = 0;
  for (const m of raw.matchAll(INLINE)) {
    out += esc(raw.slice(at, m.index));
    at = m.index + m[0].length;
    if (m[1] !== undefined) out += textOnly ? inline(m[1], base, true) : picture(m[1], reportHref(m[2], base));
    else if (m[3] !== undefined) out += textOnly ? inline(m[3], base, true) : markdownLink(m[3], reportHref(m[4], base));
    else if (m[5] !== undefined) out += esc(m[6] ?? m[5]);
    else if (m[7] !== undefined) out += `<code>${esc(m[7])}</code>`;
    else if (m[8] !== undefined) out += `<b>${inline(m[8], base, textOnly)}</b>`;
    else out += textOnly ? esc(m[9]) : link(m[9], reportHref(m[9], base));
  }
  return out + esc(raw.slice(at));
}

// a block is what a comment hangs on; its part is its nearest heading and its first 300 plain characters
const block = (html, plain, heading) => ({ kind: 'block', html, plain, heading, part: `${heading}\n${plain.slice(0, 300).trim()}` });
const starts = (l) => HEAD.test(l) || FENCE.test(l) || RULE.test(l) || LIST.test(l) || l.trimStart().startsWith('|') || l.trimStart().startsWith('>');
const cells = (line) => line.trim().replace(/^\|/, '').replace(/(?<!\\)\|$/, '').split(/(?<!\\)\|/).map((c) => c.trim().replace(/\\\|/g, '|'));

// report markdown as blocks: headings, rules and blocks, each with its html. Top-level headings take the ids the
// server gave them (`h0`, `h1` …), so the column's list jumps to them.
export function parse(text, base, depth = 0, heads = { n: 0 }) {
  const lines = text.split('\n');
  const out = [];
  let heading = '';
  for (let i = 0; i < lines.length;) {
    const l = lines[i];
    const t = l.trimStart();
    let m;
    if (!t) {
      i += 1;
    } else if (RULE.test(l)) {
      out.push({ kind: 'rule', html: '<hr>' });
      i += 1;
    } else if ((m = FENCE.exec(l))) {
      const indent = new RegExp(`^ {0,${l.length - t.length}}`);
      const code = [];
      for (i += 1; i < lines.length && !lines[i].trimStart().startsWith(m[1]); i += 1) code.push(lines[i].replace(indent, ''));
      i += 1;
      out.push(block(`<pre>${esc(code.join('\n'))}</pre>`, plainOf(code.join('\n')), heading));
    } else if ((m = HEAD.exec(l))) {
      heading = plainOf(m[2]);
      const level = Math.min(4, m[1].length + 1);
      const id = depth === 0 ? `h${heads.n++}` : '';
      out.push({ kind: 'head', html: `<h${level}${id ? ` id="${id}"` : ''}>${inline(m[2], base)}</h${level}>` });
      i += 1;
    } else if (t.startsWith('|')) {
      const start = i;
      const rows = [];
      for (; i < lines.length && lines[i].trimStart().startsWith('|'); i += 1) {
        if (!SEPARATOR.test(lines[i])) rows.push(cells(lines[i]));
      }
      const [first, ...body] = rows;
      const html = `<div class="table"><table><thead><tr>${(first ?? []).map((c) => `<th>${inline(c, base)}</th>`).join('')}</tr></thead><tbody>${body.map((r) => `<tr>${r.map((c, n) => `<td data-label="${esc(plainOf(first?.[n] ?? ''))}">${inline(c, base)}</td>`).join('')}</tr>`).join('')}</tbody></table></div>`;
      out.push(block(html, plainOf(lines.slice(start, i).join('\n')), heading));
    } else if (t.startsWith('>')) {
      const inner = [];
      for (; i < lines.length && lines[i].trimStart().startsWith('>'); i += 1) inner.push(lines[i].trimStart().replace(/^> ?/, ''));
      const quoted = inner.join('\n');
      out.push(block(`<blockquote>${parse(quoted, base, depth + 1, heads).map((b) => b.html).join('')}</blockquote>`, plainOf(quoted), heading));
    } else if ((m = LIST.exec(l))) {
      let body = m[3];
      for (i += 1; i < lines.length && lines[i].trim() && !starts(lines[i]); i += 1) body += ` ${lines[i].trim()}`;
      const mark = /\d/.test(m[2]) ? m[2] : '•';
      const depth = Math.min(3, Math.floor(m[1].length / 2));
      const text3 = body.replace(/^\[([ xX])\] /, (a, x) => (x === ' ' ? '☐ ' : '☑ '));
      out.push(block(`<p class="li" style="margin-left:${depth * 16}px"><span class="mark">${esc(mark)}</span><span>${inline(text3, base)}</span></p>`, plainOf(body), heading));
    } else {
      let body = l;
      for (i += 1; i < lines.length && lines[i].trim() && !starts(lines[i]); i += 1) body += ` ${lines[i].trim()}`;
      out.push(block(`<p>${inline(body, base)}</p>`, plainOf(body), heading));
    }
  }
  return out;
}

// a report as html, for a page that shows one without its comments (the read sheet)
export const renderDoc = (text, base = '') => parse(text, base).map((b) => b.html).join('');
export const renderInline = (text, base = '', textOnly = false) => inline(text, base, textOnly);

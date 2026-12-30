// The settings part of the setup page: find a setting by what it does, see its value, change it.
// setup.js loads it into data.settings, puts its view on the page and takes its actions.
import { esc, head, toast, openSheet, closeOverlay } from './lib.js';

const SEARCH_PAUSE_MS = 250; // typing rests this long before Frank is asked
const BUTTONS_UP_TO = 4; // more choices than this are a list to pick from

let q = '';
let marked = ''; // the setting the address named when the page was last loaded
let keyNames = false;
let timer;
let seq = 0;
let asking = null; // the change the open question is about
const edits = new Map(); // key -> { was, text }: a box he typed in and has not saved

const rowOf = (ctx, key) => ctx.data.settings.settings.find((s) => s.key === key);
const shown = (s, value = s.value) => (s.kind === 'switch' ? (value === 'true' ? 'on' : 'off') : value === '' ? 'empty' : value);

// Asks for the list again and draws it; an answer that a newer question overtook is dropped.
async function refresh(ctx) {
  const mine = ++seq;
  try {
    const answer = await ctx.get('settings', { q });
    if (mine !== seq) return;
    ctx.data.settings = answer;
    delete ctx.data.errors?.settings;
  } catch (e) {
    if (mine === seq) toast(e.message);
    return;
  }
  ctx.redraw();
}

// Sends one change. change is { value } or { back: true }; was is the value the page showed.
async function send(ctx, s, change) {
  const answer = await ctx.send('setSetting', { key: s.key, was: s.value, ...change });
  if (answer) {
    const list = ctx.data.settings.settings;
    const at = list.findIndex((x) => x.key === s.key);
    if (at >= 0) list[at] = answer.setting;
    const now = answer.setting;
    if (answer.elsewhere) {
      toast(`${now.name} was changed somewhere else: it is ${shown(now)} now. Nothing was saved. Do it again to use yours.`);
    } else {
      edits.delete(s.key);
      toast(`${now.name} is ${shown(now)}. It counts ${now.when}.`);
    }
  }
  ctx.redraw();
}

// A change that could lock him out or stop Frank asks first.
function change(ctx, s, what) {
  if (!s.ask) return send(ctx, s, what);
  asking = { key: s.key, was: s.value, what };
  const to = what.back ? 'its default' : s.secret ? 'the new value' : shown(s, what.value);
  openSheet(`<h2 class="v">${esc(s.name)}</h2><p>${esc(s.ask)}</p><p>From <b>${esc(shown(s))}</b> to <b>${esc(to)}</b>.</p>
    <p><button class="btn" data-act="settingYes">Change it</button> <button class="btn" data-act="close">Leave it</button></p>`, s.name);
  document.querySelector('#overlay [data-act=close]').focus();
}

function control(s) {
  const key = esc(s.key);
  const name = esc(s.name);
  if (s.kind === 'switch') {
    const on = s.value === 'true';
    return `<button class="btn switch" data-act="setting" data-key="${key}" data-v="${!on}" aria-pressed="${on}" aria-label="${name}">${on ? 'On' : 'Off'}</button>`;
  }
  if (s.kind === 'choice' && s.choices.length <= BUTTONS_UP_TO) {
    return `<div class="toggle wrap" role="group" aria-label="${name}">${s.choices.map((c) => `<button data-act="setting" data-key="${key}" data-v="${esc(c)}" aria-pressed="${s.value === c}">${esc(c)}</button>`).join('')}</div>`;
  }
  if (s.kind === 'choice') {
    const choices = s.choices.includes(s.value) ? s.choices : [s.value, ...s.choices];
    return `<select data-input="settingPick" data-key="${key}" aria-label="${name}">${choices.map((c) => `<option value="${esc(c)}"${c === s.value ? ' selected' : ''}>${esc(c || 'empty')}</option>`).join('')}</select>`;
  }
  if (s.kind === 'fixed') return `<span class="sub set-fixed">${esc(s.value || 'empty')}</span>`;
  const text = edits.get(s.key)?.text ?? (s.secret ? '' : s.value);
  const box = s.kind === 'number' ? 'class="numbox" type="number" step="any"'
    : s.secret ? `type="password" autocomplete="new-password" placeholder="${esc(s.value)}"` : 'type="text" autocomplete="off"';
  return `<form data-form="setting" data-key="${key}"><input ${box} data-input="settingText" data-key="${key}" value="${esc(text)}" aria-label="${name}"> <button class="btn">Save</button></form>`;
}

function row(s) {
  const edit = edits.get(s.key);
  const here = s.key === marked ? ' data-here aria-current="true"' : '';
  const back = s.back ? ` <button class="link" data-act="settingBack" data-key="${esc(s.key)}">changed, put back${s.secret ? '' : ` to ${esc(shown(s, s.default))}`}</button>`
    : s.changed ? ' <span class="sub">changed</span>' : '';
  const moved = edit && edit.was !== s.value
    ? `<span class="lv warm">Changed somewhere else while you were typing: it is ${esc(shown(s))} now. Save to use yours.</span>` : '';
  const file = s.file ? ` Change it in ${esc(s.file)}.` : '';
  return `<li class="set" data-row="setting:${esc(s.key)}"${here}><span class="set-t"><span class="v">${s.key === marked ? '▸ ' : ''}${esc(s.name)}${back}</span>
    <span class="sub">${esc(s.what)}${file} A change counts ${esc(s.when)}.${keyNames ? ` <code>${esc(s.key)}</code>` : ''}</span>${moved}</span>${control(s)}</li>`;
}

function list(data) {
  if (!data.settings.length) {
    return `<div class="empty"><p>${q.trim() ? 'No setting matches. Try one word, such as “chat” or “limit”.' : 'Every setting is at its default. Search, or pick a group.'}</p></div>`;
  }
  const groups = [...new Set(data.settings.map((s) => s.group))];
  return groups.map((g) => `<h3 class="set-g">${esc(g)}</h3><ul>${data.settings.filter((s) => s.group === g).map(row).join('')}</ul>`).join('');
}

export default {
  name: 'settings',
  // an address with a key searches for that key, so a setting the page does not list still shows, and marks its row
  load(ctx) {
    if (ctx.id !== marked) {
      marked = ctx.id;
      if (marked) q = marked;
    }
    return ctx.get('settings', { q });
  },
  refresh,

  view(ctx, data) {
    const n = data.settings.length;
    return `<section id="settings">${head('SETTINGS', q.trim() ? `${n} of ${data.total}` : `${n} changed, of ${data.total}`)}
      <div class="r-bar"><label class="vh" for="sq">Search settings</label><input id="sq" data-input="settingSearch" value="${esc(q)}" placeholder="Search settings by what they do" autocomplete="off">
      <button class="btn" data-act="keynames" aria-pressed="${keyNames}">${keyNames ? 'Hide' : 'Show'} the names used in the file</button></div>
      <div class="tags" role="group" aria-label="Groups of settings">${data.groups.map((g) => `<button data-act="settingGroup" data-g="${esc(g)}" aria-pressed="${q === g}">${esc(g)}</button>`).join('')}</div>
      <div class="sets">${list(data)}</div></section>`;
  },

  act: {
    setting(el, ctx) {
      const s = rowOf(ctx, el.dataset.key);
      if (el.dataset.v !== s.value) change(ctx, s, { value: el.dataset.v });
    },
    settingBack: (el, ctx) => change(ctx, rowOf(ctx, el.dataset.key), { back: true }),
    settingYes(el, ctx) {
      closeOverlay();
      // the value the question named, so a change since then is not written over
      const s = rowOf(ctx, asking.key);
      if (s) send(ctx, { ...s, value: asking.was }, asking.what);
    },
    settingGroup(el, ctx) {
      q = q === el.dataset.g ? '' : el.dataset.g;
      refresh(ctx);
    },
    keynames(el, ctx) {
      keyNames = !keyNames;
      ctx.redraw();
    },
  },

  submit: {
    setting(form, ctx) {
      const s = rowOf(ctx, form.dataset.key);
      const text = form.querySelector('input').value;
      if (s.secret ? edits.has(s.key) : text !== s.value) change(ctx, s, { value: text });
    },
  },

  input: {
    settingSearch(el, ctx) {
      q = el.value;
      clearTimeout(timer);
      timer = setTimeout(() => refresh(ctx), SEARCH_PAUSE_MS);
    },
    settingText(el, ctx) {
      const { key } = el.dataset;
      const s = rowOf(ctx, key);
      if (!s.secret && el.value === s.value) edits.delete(key);
      else edits.set(key, { was: edits.get(key)?.was ?? s.value, text: el.value });
    },
    settingPick(el, ctx) {
      const s = rowOf(ctx, el.dataset.key);
      const { value } = el;
      // the list shows the saved value until Frank has taken the new one
      el.value = s.value;
      el.blur();
      change(ctx, s, { value });
    },
  },
};

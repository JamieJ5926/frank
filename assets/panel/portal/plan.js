// The Plan tab: a project's finish plan as its notes have it. Nothing here ticks a step.
import { esc, head } from './lib.js';

const MARK = {
  done: ['done', '✓', 'done'],
  now: ['doing', '●', 'being done now'],
  yours: ['ask', '?', 'needs you'],
  todo: ['', '○', 'not done yet'],
};

let landed; // app.js creates one query object per navigation and keeps it across redraws
const opened = new Set(); // steps whose details are open, and files being read
const again = new Set(); // answered steps he is answering again
const pending = new Map(); // step id -> an answer that can still be undone
const unsent = new Map(); // step id -> an answer that did not go through, back in its box
const startOffers = new Set(); // step ids whose answer waits for a chat to be started

// The notes' own marks: code, bold, links. Links into his files show as their name.
const rich = (text) => esc(text)
  .replace(/`([^`]+)`/g, '<code>$1</code>')
  .replace(/\*\*([^*]+)\*\*/g, '<b>$1</b>')
  .replace(/\[\[([^\]|]+)(?:\|([^\]]+))?\]\]/g, (all, note, name) => name || note)
  .replace(/\[([^\]]+)\]\((https?:[^)\s]+)\)/g, '<a href="$2" target="_blank" rel="noopener">$1</a>')
  .replace(/\[([^\]]+)\]\((?:file:)[^)\s]+\)/g, '$1');

// Text between backticks in a chat line shows as inline code, escaped first.
const withCode = (text) => esc(text).replace(/`([^`]+)`/g, '<code>$1</code>');

const dis = (ctx) => (ctx.down ? ' disabled' : '');

function answers(ctx, step, undoMs) {
  const id = esc(step.id);
  const held = pending.get(step.id);
  if (held) {
    return `<span class="sub">You said: ${esc(held.text)} <button class="link" data-act="planUndo" data-id="${id}">Undo</button></span>`;
  }
  const said = step.said.map((c) => `<span class="sub">${c.who === 'you' ? 'You said' : esc(c.who)}: ${withCode(c.text)}</span>`).join('');
  const offer = startOffers.has(step.id) || step.offer === 'startChat';
  if (step.state !== 'yours') return said;
  if (said && !again.has(step.id) && !unsent.has(step.id) && !offer) {
    return `${said}<span class="sub"><button class="link" data-act="planAgain" data-id="${id}">Say something else</button></span>`;
  }
  const say = (text, label) => `<button type="button" class="btn" data-act="planSay" data-id="${id}" data-undo="${undoMs}" data-v="${text}"${dis(ctx)}>${label}</button>`;
  return `${said}<span class="row-btns">${say('yes', 'Yes')}${say('not yet', 'Not yet')}</span>
    <form class="reply" data-form="planSay" data-id="${id}" data-undo="${undoMs}"><label class="vh" for="plan-${id}">Answer in your own words</label>
      <input id="plan-${id}" name="text" data-draft="plan-${id}" value="${esc(unsent.get(step.id) || '')}" placeholder="Or answer in your own words" autocomplete="off"${dis(ctx)}>
      <button class="btn"${dis(ctx)}>Send</button></form>
    ${offer ? `<p><button type="button" class="btn primary" data-act="startChat" data-id="${id}"${dis(ctx)}>Start a chat for this project</button></p>` : ''}`;
}

function stepRow(ctx, step, undoMs) {
  const [cls, mark, words] = MARK[step.state];
  const id = esc(step.id);
  const open = opened.has(step.id);
  const facts = [...(step.who ? [['Who', step.who]] : []), ...(step.proof ? [['Proof', step.proof]] : []), ...step.more, ['Written in', `${step.file}, line ${step.line}`]];
  const here = ctx.id === step.id ? ' data-here tabindex="-1"' : '';
  return `<li class="${cls}" data-row="${id}"${here}><span class="mk" aria-hidden="true">${mark}</span>
    <span class="plan-t"><span>${step.number ? `${esc(step.number)}. ` : ''}${rich(step.title)}<span class="vh"> (${words})</span></span>
      ${step.detail ? `<span class="sub">${rich(step.detail)}</span>` : ''}${answers(ctx, step, undoMs)}
      ${open ? `<dl class="facts">${facts.map(([name, text]) => `<dt>${esc(name)}</dt><dd>${rich(text)}</dd>`).join('')}</dl>` : ''}</span>
    <button class="link" data-act="planOpen" data-id="${id}" aria-expanded="${open}">${open ? 'less' : 'details'}</button></li>`;
}

// A table of numbers to beat: a real table with its header row. Its met cell reads in words and colour, the figures
// show in the row, and the columns after them sit behind a click on the row. On a phone each row stacks under its names.
function numbersRow(names, width, row) {
  if (row.group) return `<tr class="goal-group"><th scope="rowgroup" colspan="${width}">${rich(row.measure)}</th></tr>`;
  const number = names.number !== null ? `<td class="goal-col" data-label="${esc(names.number)}">${esc(row.number || '')}</td>` : '';
  const more = row.more.length ? `<details class="goal-more"><summary>More</summary><dl class="facts">${row.more.map(([name, text]) => `<dt>${esc(name)}</dt><dd>${rich(text)}</dd>`).join('')}</dl></details>` : '';
  const measure = `<th scope="row" class="goal-m" data-label="${esc(names.measure)}">${rich(row.measure)}${more}</th>`;
  const met = names.met !== null ? `<td class="goal-col goal-met ${row.metKind}" data-label="${esc(names.met)}">${rich(row.metText)}</td>` : '';
  const shown = row.shown.map((text, at) => `<td data-label="${esc(names.shown[at])}">${text ? rich(text) : '–'}</td>`).join('');
  return `<tr>${number}${measure}${met}${shown}</tr>`;
}

function numbersTable(table) {
  const names = table.head;
  const heads = [
    names.number !== null && `<th scope="col" class="goal-col">${esc(names.number)}</th>`,
    `<th scope="col">${esc(names.measure)}</th>`,
    names.met !== null && `<th scope="col" class="goal-col">${esc(names.met)}</th>`,
    ...names.shown.map((name) => `<th scope="col">${esc(name)}</th>`),
  ].filter(Boolean);
  const rows = table.rows.map((row) => numbersRow(names, heads.length, row)).join('');
  return `<div class="goals-wrap"><table class="goals"><thead><tr>${heads.join('')}</tr></thead><tbody>${rows}</tbody></table></div>`;
}

// The file's first table of numbers stands above its steps, open. Later ones stand below them, each folded under its heading and row count.
function numbers(data, file) {
  const [first, ...later] = data.numbers.filter((table) => table.file === file.file);
  const above = first ? `${head(esc(first.heading || file.file))}${numbersTable(first)}` : '';
  const below = later.map((table) => `<details class="goal-fold"><summary>${head(esc(table.heading || file.file), `${table.rows.filter((row) => !row.group).length} rows`)}</summary>${numbersTable(table)}</details>`).join('');
  return { above, below };
}

function groups(ctx, data, file) {
  const out = [];
  for (const step of data.steps.filter((s) => s.file === file.file)) {
    const last = out.at(-1);
    if (last && last.name === step.group) last.steps.push(step);
    else out.push({ name: step.group, steps: [step] });
  }
  return out.map((g) => `${head(esc(g.name || file.file), `${g.steps.filter((s) => s.state === 'done').length} of ${g.steps.length} done`)}
    <ol class="plan">${g.steps.map((s) => stepRow(ctx, s, data.undoMs)).join('')}</ol>`).join('');
}

function fileBody(ctx, data, file) {
  const { above, below } = numbers(data, file);
  return above + groups(ctx, data, file) + below;
}

// A file with no steps in it shows as it is written; one that can't be read says so.
function otherFile(file) {
  if (file.error) return `${head(esc(file.file))}<p class="sub">${esc(file.error)}</p>`;
  if (file.text === null) return '';
  return `${head(esc(file.file), 'no steps found, so this is the note itself')}<div class="body" style="white-space:pre-wrap">${rich(file.text)}</div>`;
}

function empty(ctx, data) {
  const names = data.looksFor.map((name) => `“${esc(name)}”`).join(' or ');
  const how = data.hasNotes
    ? `Ask in its chat for a finish plan. It goes in this project's notes as ${names} and shows here by itself.`
    : `This project has no notes folder yet. Name one in the <code>panel.notes</code> setting, put a finish plan in it as ${names}, and it shows here.`;
  return `<div class="empty"><p class="v">No plan yet.</p><p>${how}</p>
    <p><a class="btn" href="#project/${esc(ctx.project)}/chat">Open the chat</a></p></div>`;
}

function summary(data) {
  const now = data.steps.filter((s) => s.state === 'now').length;
  const yours = data.steps.filter((s) => s.state === 'yours').length;
  const next = data.steps.find((s) => s.state === 'todo');
  return [
    data.parked ? 'Parked: nothing is asked of you until you bring it back' : '',
    now ? `${now} being done now` : '',
    yours ? `${yours} ${yours === 1 ? 'needs' : 'need'} you` : '',
    next ? `next: ${rich(next.title)}` : '',
  ].filter(Boolean).join(' · ');
}

function view(ctx, data) {
  if (ctx.id && landed !== ctx.query && data.steps.some((step) => step.id === ctx.id)) {
    landed = ctx.query;
    history.replaceState(null, '', '#project/' + encodeURIComponent(ctx.project) + '/plan');
    opened.add(ctx.id);
    requestAnimationFrame(() => {
      if (landed === ctx.query) document.querySelector('#view .plan [data-here]')?.focus({ preventScroll: true });
    });
  }
  if (!data.files.length) return `<div class="plan-tab">${empty(ctx, data)}</div>`;
  const all = data.done + data.open;
  return `<div class="plan-tab">${all ? `${head('PLAN', `${data.done} of ${all} done`)}
    <div class="progress" aria-hidden="true">${data.steps.map((s) => `<i class="${s.state === 'done' ? 'on' : ''}"></i>`).join('')}</div>
    <p class="sub">${summary(data)}</p>` : ''}
    ${data.files.map((file) => (file.error || file.text !== null ? otherFile(file) : fileBody(ctx, data, file))).join('')}
    ${data.dropped ? `<p class="sub">${data.dropped} more ${data.dropped === 1 ? 'is' : 'are'} written down as not wanted.</p>` : ''}</div>`;
}

// An answer waits here while it can be undone, then goes to the project's chat.
async function deliver(id, ctx, project, text) {
  let sent = null;
  try {
    sent = await ctx.send('step', { project, step: id, text });
  } catch { /* send has already said why */ }
  if (sent?.offer === 'startChat') {
    unsent.set(id, text);
    startOffers.add(id);
  } else if (sent && !sent.error) {
    again.delete(id);
    unsent.delete(id);
    startOffers.delete(id);
    const box = document.getElementById(`plan-${id}`);
    if (box && box.value === text) {
      box.value = '';
      box.dispatchEvent(new Event('input', { bubbles: true }));
    }
  } else {
    unsent.set(id, text);
  }
  ctx.redraw();
}

async function send(id) {
  const held = pending.get(id);
  if (!held) return;
  clearTimeout(held.timer);
  pending.delete(id);
  await deliver(id, held.ctx, held.project, held.text);
}

function hold(ctx, id, text, undoMs) {
  if (!text || ctx.down) return;
  unsent.delete(id);
  pending.set(id, { ctx, project: ctx.project, text, timer: setTimeout(() => send(id), undoMs) });
  ctx.redraw();
}

// Leaving the page or locking the phone stops its clock, so what still waits goes out now.
function leave() {
  for (const [id, held] of pending) {
    clearTimeout(held.timer);
    fetch('/api/do', {
      method: 'POST',
      keepalive: true,
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ do: 'step', project: held.project, step: id, text: held.text }),
    }).then((r) => (r.ok ? r.json() : null)).then((sent) => {
      if (sent?.offer === 'startChat') {
        unsent.set(id, held.text);
        startOffers.add(id);
      } else if (sent && !sent.error) {
        again.delete(id);
        unsent.delete(id);
        startOffers.delete(id);
        const box = document.getElementById(`plan-${id}`);
        if (box && box.value === held.text) {
          box.value = '';
          box.dispatchEvent(new Event('input', { bubbles: true }));
        }
      } else {
        unsent.set(id, held.text);
      }
      try { held.ctx.redraw(); } catch { /* page is going away */ }
    }, () => {
      unsent.set(id, held.text);
      try { held.ctx.redraw(); } catch { /* page is going away */ }
    });
  }
  pending.clear();
}
addEventListener('pagehide', leave);
document.addEventListener('visibilitychange', () => { if (document.hidden) leave(); });

// The Plan tab's right column: how many numbers are met and not met, with the ones not met named, and who has
// which part. A part with no data is left out.
export function column(ctx, data) {
  if (!data?.files?.length) return '';
  const parts = [];
  const rows = (data.numbers ?? []).flatMap((table) => table.rows.filter((row) => !row.group));
  const measured = rows.filter((row) => row.metKind === 'met' || row.metKind === 'not-met');
  if (measured.length) {
    const met = measured.filter((row) => row.metKind === 'met').length;
    const notMet = measured.filter((row) => row.metKind === 'not-met');
    parts.push(`<section>${head('NUMBERS', `${met} met · ${notMet.length} not met`)}
      <div class="progress" aria-hidden="true">${measured.map((row) => `<i class="${row.metKind === 'met' ? 'on' : ''}"></i>`).join('')}</div>
      ${notMet.length ? `<ul class="now">${notMet.map((row) => `<li><span class="v">${rich(row.measure)}</span>${row.metText ? `<span class="sub">${rich(row.metText)}</span>` : ''}</li>`).join('')}</ul>` : ''}</section>`);
  }
  const working = data.steps.filter((step) => step.state !== 'done' && (step.who || step.state === 'now'));
  if (working.length) {
    parts.push(`<section>${head('WHO WORKS ON WHAT', String(working.length))}<ul class="now">${working.map((step) => `<li><button class="col-link" data-act="planJump" data-id="${esc(step.id)}"><span class="v">${rich(step.who || 'an agent')}</span><span class="sub">${rich(step.title)} · ${esc(MARK[step.state][2])}</span></button></li>`).join('')}</ul></section>`);
  }
  return parts.join('');
}

const flip = (set, id) => { if (!set.delete(id)) set.add(id); };

export default {
  name: 'plan',
  load: (ctx) => ctx.get('plan', { project: ctx.project }),
  column,
  view,
  row: (ctx, step) => stepRow(ctx, step, ctx.data.undoMs),
  act: {
    planOpen(el, ctx) { flip(opened, el.dataset.id); ctx.redraw(); },
    planJump(el, ctx) {
      opened.add(el.dataset.id);
      ctx.redraw();
      requestAnimationFrame(() => document.querySelector(`[data-row="${CSS.escape(el.dataset.id)}"]`)?.scrollIntoView({ block: 'center' }));
    },
    planAgain(el, ctx) { again.add(el.dataset.id); ctx.redraw(); },
    planSay(el, ctx) { hold(ctx, el.dataset.id, el.dataset.v, Number(el.dataset.undo)); },
    planUndo(el, ctx) {
      const held = pending.get(el.dataset.id);
      if (!held) return;
      clearTimeout(held.timer);
      pending.delete(el.dataset.id);
      if (!['yes', 'not yet'].includes(held.text)) unsent.set(el.dataset.id, held.text);
      ctx.redraw();
    },
    async startChat(el, ctx) {
      const id = el.dataset.id;
      el.disabled = true;
      const started = await ctx.send('startChat', { project: ctx.project });
      if (!started) {
        el.disabled = false;
        return;
      }
      // startChat on the server sends the answers held on the step.
      startOffers.delete(id);
      unsent.delete(id);
      ctx.reload();
    },
  },
  submit: {
    planSay(form, ctx) { hold(ctx, form.dataset.id, form.elements.text.value.trim(), Number(form.dataset.undo)); },
  },
  keys: {},
};

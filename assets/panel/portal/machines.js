// The machines part of the setup page: which computers are up, how busy each is and what it is working on.
// setup.js loads it into data.machines, keeps data.machines.rows in step with the live rows and draws its view.
import { esc, head, pn, clock, count } from './lib.js';

// Load for each core: from 1.5 it is overloaded, from 0.9 full.
const busy = (load) => (load >= 1.5 ? ['hot', 'Up, overloaded'] : load >= 0.9 ? ['warm', 'Up, full'] : ['ok', 'Up, has room']);

const full = (pct) => (pct >= 90 ? 'hot' : pct >= 75 ? 'warm' : 'ok');

// What is known about the machine now: [level, the state, a line under it].
function status(m, lost) {
  const heard = m.heardAt ? `Last heard from ${clock(m.heardAt)}.` : 'Not heard from since Frank last started.';
  if (lost) return ['warm', 'Not known now', heard];
  if (m.state === 'down') return ['hot', 'Can’t be reached', `${heard} Frank can’t tell whether it is off or only cut off.`];
  if (m.state === 'waiting') return ['warm', 'No numbers yet', 'Frank has not heard from it yet.'];
  const [level, word] = m.load == null ? ['ok', 'Up'] : busy(m.load);
  return [level, word, heard];
}

/// The machine's level and its state in a word, for a short line elsewhere, such as the Agents column.
export function machineState(m, lost) {
  const [level, word] = status(m, lost);
  return { level, word };
}

// A bar with its number as text. Old numbers are dimmed and carry no colour.
const meter = (label, pct, text, old) => `<li><span class="sub">${label}</span><span class="meter ${old ? '' : full(pct)}"><i style="width:${Math.min(pct, 100)}%"></i></span><span>${text}</span></li>`;

function meters(m, old) {
  const list = [
    m.load == null ? '' : meter('Load', Math.round(m.load * 100), `${m.load} a core`, old),
    m.memoryPercent == null ? '' : meter('Memory', m.memoryPercent, `${m.memoryPercent}% full`, old),
    m.diskFreeGb == null || m.diskPercent == null ? '' : meter('Disk', m.diskPercent, `${m.diskFreeGb} GB free`, old),
  ].join('');
  if (!list) return '';
  const mark = old ? `<p class="lv warm">Old numbers${m.heardAt ? `, from ${clock(m.heardAt)}` : ''}</p>` : '';
  return `${mark}<ul class="meters"${old ? ' style="opacity:.55"' : ''}>${list}</ul>`;
}

function work(m, old) {
  const builds = [
    m.buildsRunning ? `${count(m.buildsRunning, 'build')} running` : '',
    m.buildsWaiting ? `${count(m.buildsWaiting, 'build')} waiting` : '',
  ].filter(Boolean).join(', ') || 'no builds';
  const agents = m.agents == null ? '' : `${count(m.agents, 'agent')}, `;
  const line = `${old && m.state !== 'waiting' ? 'Frank still counts here: ' : ''}${agents}${builds}`;
  const projects = m.on.map((o) => `<li>${pn(o.project)}<span class="sub">${count(o.agents, 'agent')}</span></li>`).join('');
  return `<p class="v">${line}</p>${projects ? `<ul class="on-it">${projects}</ul>` : ''}`;
}

function card(m, lost) {
  const old = lost || m.state !== 'up';
  const [level, word, note] = status(m, lost);
  const facts = [
    m.cores ? `<dt>Cores</dt><dd>${m.cores}</dd>` : '',
    m.memoryGb ? `<dt>Memory</dt><dd>${m.memoryGb} GB</dd>` : '',
  ].join('');
  return `<article class="machine" data-row="machine:${esc(m.id)}"><h3><span class="v">${esc(m.name)}</span>${m.here ? ' <span class="sub">Frank runs here</span>' : ''}</h3>
    <p class="lv ${level}">${word}</p><p class="sub">${esc(note)}</p>
    ${meters(m, old)}${work(m, old)}${facts ? `<dl class="facts">${facts}</dl>` : ''}</article>`;
}

export default {
  name: 'machines',

  load: (ctx) => ctx.get('machines'),

  view(ctx, data) {
    if (!data) return '';
    const machines = data.rows.filter((r) => r.id !== 'queue');
    const queue = data.rows.find((r) => r.id === 'queue');
    const waiting = queue ? `<p class="lv warm">${count(queue.waiting, 'build')} waiting for a free place</p>` : '';
    const list = machines.length ? `<div class="machines">${machines.map((m) => card(m, ctx.down)).join('')}</div>` : '<p class="sub">No computers reported yet.</p>';
    return `<section id="machines">${head('MACHINES', machines.length ? String(machines.length) : '')}${waiting}${list}</section>`;
  },

  act: {},
};

import { esc, head, money, pn } from './lib.js';

// Costs: what is left of each allowance, what the calls cost over time, and today's totals. Same markup as the mock-up.

const REFRESH_MS = 60000;
const SLOW_MS = 3000;
const ADDING = 'Adding it up…';
const SLOW = 'Frank is taking a while to answer…';
const SPAN = { hour: 'the last 24 hours', '12h': 'the last week', day: 'the last two weeks', week: 'the last four weeks' };
const PROJ_SPAN = { day: 'today', week: 'this week', month: 'this month' };
const FAMILIES = ['Sonnet', 'Opus', 'Haiku', 'DeepSeek'];
const TOKENS = [['Reused', 'reused'], ['Sent', 'sent'], ['Saved for reuse', 'saved'], ['Written', 'written']];

// what he picked on this page; it lasts until the page is loaded again
const pick = { cost: 'money', bar: 'day', at: null, hide: {}, proj: 'day', sort: 'paid', up: false, open: null };
const spent = {}; // size of a bar -> the last answer for it, or { error }
const projSpent = {}; // project span -> the last answer for it, or { error }
const loading = {};
const slow = {};
let current = null;
// one object for the page's life: a redraw asked for by an older load hands back the same numbers, never stale ones
const held = {};
let again;

// ---------- times ----------
const date = (ms, opts) => new Date(ms).toLocaleDateString('en-NZ', opts);
// a day or a week of bars is a day as `frank usage` counts it, so its name is the UTC date
const longDay = (ms, timeZone = 'UTC') => date(ms, { weekday: 'long', day: 'numeric', month: 'long', timeZone }).replace(',', '');
// an hour is an hour on his clock, so its day is his own
const ownDay = (ms) => longDay(ms, undefined);
const dayNumber = (ms) => { const d = new Date(ms); return Math.round(Date.UTC(d.getFullYear(), d.getMonth(), d.getDate()) / 86400000); };

function hourOf(ms) {
  const d = new Date(ms);
  const minutes = d.getMinutes() ? `:${String(d.getMinutes()).padStart(2, '0')}` : '';
  if (!minutes && d.getHours() === 0) return 'midnight';
  return `${d.getHours() % 12 || 12}${minutes}${d.getHours() < 12 ? 'am' : 'pm'}`;
}

// "7:30pm today", "1:40am tonight", "Tue 8pm", "Sun 3 Jan"
function when(ms) {
  const days = dayNumber(ms) - dayNumber(Date.now());
  if (days <= 0) return `${hourOf(ms)} today`;
  if (days === 1) return `${hourOf(ms)} ${new Date(ms).getHours() < 5 ? 'tonight' : 'tomorrow'}`;
  if (days < 7) return `${date(ms, { weekday: 'short' })} ${hourOf(ms)}`;
  return date(ms, { weekday: 'short', day: 'numeric', month: 'short' }).replace(',', '');
}

// a run-out time is a guess, so it is given to ten minutes
const about = (ms) => `about ${when(Math.round(ms / 600000) * 600000)}`;
// Home's short version gives the clock time only, to the ten minutes.
const clockAbout = (ms) => `about ${hourOf(Math.round(ms / 600000) * 600000)}`;

// ---------- allowances ----------
const list = (words, most = 3) => {
  const shown = words.length > most ? [...words.slice(0, most - 1), `${words.length - most + 1} more`] : words;
  return shown.length < 2 ? shown.join('') : `${shown.slice(0, -1).join(', ')} and ${shown.at(-1)}`;
};
const soonest = (key) => (a, b) => (a.first[key] ?? Infinity) - (b.first[key] ?? Infinity);

// `disabledUntil` is absent or null on an enabled account (and in older /api/costs answers).
const isDisabled = (a) => typeof a.disabledUntil === 'number';
const disabledText = (a) => `disabled until ${when(a.disabledUntil)}`;

// Every enabled allowance with its first window: the one that stops the work first.
function sorted(data) {
  const read = data.allowances.filter((a) => !isDisabled(a) && a.windows.length).map((a) => ({ name: a.name, first: a.windows[0] }));
  const of = (pace) => read.filter((a) => a.first.pace === pace);
  return { read, out: of('runsOut').sort(soonest('runsOut')), used: of('usedUp').sort(soonest('startsAgain')), enough: of('enough'), early: of('early') };
}

const back = (a) => `${esc(a.name)}${a.first.startsAgain ? `, ${when(a.first.startsAgain)}` : ''}`;

function headline(data) {
  const { read, out, used, enough, early } = sorted(data);
  const disabled = data.allowances.filter(isDisabled);
  const disabledSays = disabled.length ? `${list(disabled.map((a) => `${esc(a.name)} is ${disabledText(a)}`))}.` : '';
  if (!read.length) return disabledSays || 'Frank can’t read any allowance yet.';
  if (used.length === read.length && !disabled.length) return `Everything is used up. The first one back is <b>${back(used[0])}</b>.`;
  const names = (group) => list(group.map((a) => esc(a.name)));
  const says = [];
  if (out.length) says.push(`At this rate ${list(out.map((a) => `${esc(a.name)} runs out <b>${about(a.first.runsOut)}</b>`))}.`);
  if (used.length) says.push(`${names(used)} ${used.length === 1 ? 'is' : 'are'} used up.`);
  if (enough.length) says.push(`${names(enough)} ${enough.length === 1 ? 'has enough until it starts again' : 'have enough until they start again'}.`);
  if (early.length) says.push(`It is too early to say for ${names(early)}.`);
  return [says.join(' '), disabledSays].filter(Boolean).join(' ');
}

const PACE = {
  usedUp: () => 'used up',
  runsOut: (w) => `runs out ${about(w.runsOut)}`,
  enough: () => 'enough until it starts again',
  early: () => 'too early to say',
};

const leftText = (w) => (w.left === null ? '?' : `${Math.round(w.left)}% left`);

function allowance(a) {
  if (isDisabled(a)) {
    const binding = bindingWindows(a);
    const extra = binding.length
      ? `<span class="sub" style="grid-column:1/-1;order:4">${binding.map((x) => `${esc(x.name)}: ${x.pace === 'usedUp' ? 'used up' : leftText(x)}${x.startsAgain ? `, ${x.pace === 'usedUp' ? 'back' : 'resets'} ${when(x.startsAgain)}` : ''}`).join(' · ')}</span>`
      : '';
    return `<li class="acct"><span class="v">${esc(a.name)}</span><span class="meter unread" role="img" aria-label="disabled"><i style="width:0%"></i></span>
        <span class="num">–</span><span>${disabledText(a)}</span><span class="sub"></span>${extra}</li>`;
  }
  const w = a.windows[0];
  if (!w) {
    return `<li class="acct"><span class="v">${esc(a.name)}</span><span class="meter unread" role="img" aria-label="unknown"><i style="width:0%"></i></span>
        <span class="num">?</span><span>Frank can’t read this one</span><span class="sub"></span></li>`;
  }
  const level = w.pace === 'usedUp' || (w.pace === 'runsOut' && w.left <= 10) ? 'hot' : w.pace === 'runsOut' ? 'warm' : 'ok';
  const starts = w.startsAgain ? `${w.pace === 'usedUp' ? 'back' : 'resets'} ${when(w.startsAgain)}` : '';
  // the other windows of the same allowance, on a line of their own under the row; when any window is
  // used up or low, only the other binding windows, never a healthy one
  const binding = bindingWindows(a);
  const restWindows = binding.length ? binding.filter((x) => x !== w) : (a.windows.length > 1 ? a.windows : []);
  const rest = restWindows.length
    ? `<span class="sub" style="grid-column:1/-1;order:4">${restWindows.map((x) => `${esc(x.name)}: ${leftText(x)}${x !== w && x.startsAgain ? `, resets ${when(x.startsAgain)}` : ''}`).join(' · ')}</span>` : '';
  return `<li class="acct"><span class="v">${esc(a.name)}</span>
        <span class="meter ${level}" role="img" aria-label="${w.left === null ? 'unknown' : leftText(w)}"><i style="width:${w.left ?? 0}%"></i></span>
        <span class="num">${leftText(w)}</span>
        <span class="${level === 'hot' ? 'bad' : level === 'warm' ? 'warn' : ''}">${PACE[w.pace](w)}</span><span class="sub">${starts}</span>${rest}</li>`;
}

// The windows Home shows for each account, in server order: only the used-up or low (binding) windows
// when there are any, so a healthy window never sits beside one; else short/week, else all its windows.
const SPAN_OF = { short: 'of 5 hours', week: 'this week', month: 'this month' };
const LOW = 20; // percent left
const spanOf = (w) => SPAN_OF[w.kind] ?? `in ${esc(w.name)}`;
const isUsedUp = (w) => w.pace === 'usedUp' || w.left === 0;
const isLow = (w) => w.pace === 'runsOut' || (w.left !== null && w.left <= LOW);
const bindingWindows = (a) => a.windows.filter((w) => isUsedUp(w) || isLow(w));
const shownWindows = (a) => {
  const binding = a.windows.filter((w) => isUsedUp(w) || isLow(w));
  if (binding.length) return binding;
  const main = a.windows.filter((w) => w.kind === 'short' || w.kind === 'week');
  return main.length ? main : a.windows;
};

// A masked address does not say whose it is, so two accounts with the same one are told apart by their provider.
const named = (a, all) => esc(all.some((o) => o !== a && o.name === a.name) ? `${a.name} (${a.provider})` : a.name);

function leftLine(w) {
  const span = spanOf(w);
  const usedUp = isUsedUp(w);
  const says = usedUp ? `<span class="bad">used up</span> ${span}`
    : w.left === null ? `no figure ${w.kind === 'short' ? 'for 5 hours' : span.replace(/^in /, 'for ')}`
      : `<span class="v">${Math.round(w.left)}% left</span> ${span}`;
  // the short window starts again within hours, so the time alone says when; the wide right column hides the words
  // before the time by style so it does not break over two lines there
  const starts = w.startsAgain ? ` <span class="sub">· <span class="say">starts again </span><span class="nw">${w.kind === 'short' ? hourOf(w.startsAgain) : when(w.startsAgain)}</span></span>` : '';
  const level = isLow(w) ? (w.left <= 10 ? ' hot' : ' warm') : '';
  const bar = usedUp || w.left === null ? '' : `<span class="meter${level}" aria-hidden="true"><i style="width:${w.left}%"></i></span>`;
  return `<p>${says}${starts}</p>${bar}`;
}

function account(a, all) {
  if (isDisabled(a)) return `<li><span class="v">${named(a, all)}</span><p>${disabledText(a)}</p>${bindingWindows(a).map(leftLine).join('')}</li>`;
  const shown = shownWindows(a);
  return `<li><span class="v">${named(a, all)}</span>${shown.length ? shown.map(leftLine).join('') : '<p>no figure</p>'}</li>`;
}

// The sentence over the bars says what they say: each account that runs out and when, each used up, each low.
// `Enough` only when none is.
function summary(all) {
  const disabled = all.filter(isDisabled);
  const disabledSays = disabled.length
    ? `${list(disabled.map((a) => `${named(a, all)} is ${disabledText(a)}`))}.`
    : '';
  const read = all.filter((a) => !isDisabled(a) && a.windows.length);
  if (!read.length) return disabledSays || 'Frank can’t read any allowance yet.';
  const used = [];
  const out = [];
  const low = [];
  for (const a of read) {
    const windows = shownWindows(a);
    const name = named(a, all);
    const gone = windows.find(isUsedUp);
    const ends = windows.filter((w) => w.pace === 'runsOut').sort((x, y) => x.runsOut - y.runsOut)[0];
    const little = windows.find(isLow);
    if (gone) used.push({ name, startsAgain: gone.startsAgain });
    else if (ends) out.push({ name, at: ends.runsOut });
    else if (little) low.push(`${name} has ${Math.round(little.left)}% left ${spanOf(little)}`);
  }
  if (used.length === read.length) {
    used.sort((x, y) => (x.startsAgain ?? Infinity) - (y.startsAgain ?? Infinity));
    return `<span class="bad">All used up.</span>${used[0].startsAgain ? ` First back: ${used[0].name}, ${when(used[0].startsAgain)}.` : ''}${disabledSays ? ` ${disabledSays}` : ''}`;
  }
  // within a day the clock time says when; further off it needs its day
  const until = (at) => (at - Date.now() < 86400000 ? clockAbout(at) : about(at));
  // the sentence names at most two accounts, the ones that run out first; the rest are counted
  const parts = [
    ...out.sort((x, y) => x.at - y.at).map((a, i) => `${a.name} ${i ? '' : 'lasts '}until ${until(a.at)}`),
    ...low,
    ...used.map((a) => `${a.name} is used up`),
  ];
  if (parts.length) {
    const rest = parts.length - 2;
    const says = [`${parts.slice(0, 2).join(', ')}.`];
    if (rest > 0) says.push(`${rest} more ${rest === 1 ? 'is' : 'are'} ${out.length || low.length ? 'low or used up' : 'used up'}.`);
    return `<span class="warn">${out.length || low.length ? 'Running low.' : 'Used up.'}</span> ${says.join(' ')}${disabledSays ? ` ${disabledSays}` : ''}`;
  }
  if (disabledSays) return disabledSays;
  return read.every((a) => shownWindows(a).every((w) => w.pace === 'early')) ? 'Too early to say how long it lasts.' : 'Enough until it starts again.';
}

// The Costs page's right column: each account and when its window starts again.
function columnAccounts(data) {
  const all = data?.allowances ?? [];
  if (!all.length) return '';
  const rows = all.map((a) => {
    if (isDisabled(a)) {
      return `<li><span class="v">${named(a, all)}</span><span class="sub">${disabledText(a)}</span></li>`;
    }
    const w = a.windows[0];
    if (!w) {
      return `<li><span class="v">${named(a, all)}</span><span class="sub">Frank can’t read this one</span></li>`;
    }
    const left = w.pace === 'usedUp' ? 'used up' : w.left === null ? 'no figure' : leftText(w);
    const level = w.pace === 'usedUp' || w.left === 0 ? 'bad' : isLow(w) ? 'warn' : '';
    // the window that stops the work first leads; when it has no reset time, the next window that has one answers
    const again = w.startsAgain ?? a.windows.find((x) => x.startsAgain)?.startsAgain ?? null;
    const starts = again ? `${w.pace === 'usedUp' ? 'back' : 'resets'} ${when(again)}` : 'no reset time';
    return `<li><span class="v">${named(a, all)}</span><span class="${level}">${left}</span><span class="sub">${starts}</span></li>`;
  }).join('');
  return `<section>${head('ACCOUNTS', 'when each starts again')}<ul class="col-accts">${rows}</ul></section>`;
}

// Home's short version.
export function allowanceMini(ctx, data) {
  if (!data?.allowances?.length) return '';
  const all = data.allowances;
  return `<section>${head('ALLOWANCE', '', '<a class="more" href="#costs">all →</a>')}<p>${summary(all)}</p><ul class="lefts">${all.map((a) => account(a, all)).join('')}</ul></section>`;
}

// ---------- over time ----------
const TITLE = {
  hour: (ms) => `${ownDay(ms)}, ${String(new Date(ms).getHours()).padStart(2, '0')}:00`,
  '12h': (ms) => `12 hours from ${hourOf(ms)} ${ownDay(ms)}`,
  day: longDay,
  week: (ms) => `The week from ${date(ms, { day: 'numeric', month: 'long', timeZone: 'UTC' })}`,
};
const LABEL = {
  hour: (ms) => String(new Date(ms).getHours()).padStart(2, '0'),
  '12h': (ms) => `${new Date(ms).getDate()} ${new Date(ms).getHours() < 12 ? 'am' : 'pm'}`,
  day: (ms) => String(new Date(ms).getUTCDate()),
  week: (ms) => date(ms, { day: 'numeric', month: 'short', timeZone: 'UTC' }),
};

// "claude-sonnet-5-6" reads as "Sonnet 5.6"; any other model keeps its own name, without its seller.
function modelName(id) {
  const own = id.split('/').at(-1);
  const claude = /^claude-([a-z]+)-(\d+)-(\d+)/.exec(own);
  return claude ? `${claude[1][0].toUpperCase()}${claude[1].slice(1)} ${claude[2]}.${claude[3]}` : own;
}
const family = (id) => FAMILIES.find((f) => id.toLowerCase().includes(f.toLowerCase())) ?? 'Others';
const dollars = (nano) => nano / 1e9;
const tokenText = (n) => (n >= 1e9 ? `${(n / 1e9).toFixed(1)}B` : n >= 1e6 ? `${Math.round(n / 1e6)}M` : n >= 1e3 ? `${Math.round(n / 1e3)}k` : String(n));
// Paid money and account use are two numbers and are never added: account use is what its calls would cost at list price.
const splitText = (paidNano, listNano) => `Paid ${money(dollars(paidNano))} · Account use, would cost at list price ${money(dollars(listNano))} (not added)`;

// A bar's parts by name. The money is paid money alone: account use is not in the bars, so it is never stacked in them.
function partsOf(bar) {
  if (!bar.total) return {};
  if (pick.cost === 'tokens') return Object.fromEntries(TOKENS.map(([name, key]) => [name, bar.total[key]]));
  const parts = {};
  for (const m of bar.models) parts[family(m.model)] = (parts[family(m.model)] ?? 0) + dollars(m.paidNano);
  return parts;
}

// The span's paid money and account list price, summed over its providers.
const spanSplit = (answer) => {
  const sum = (key) => answer.providers.reduce((n, p) => n + p[key], 0);
  return splitText(sum('paidNano'), sum('listNano'));
};

const toggle = (act, now, opts, label) => `<div class="toggle" role="group" aria-label="${label}">${opts.map(([v, l]) => `<button data-act="${act}" data-v="${v}" aria-pressed="${now === v}">${l}</button>`).join('')}</div>`;

function chart(answer) {
  const usd = pick.cost === 'money';
  const amount = usd ? money : tokenText;
  const series = usd ? [...FAMILIES, 'Others'] : TOKENS.map(([name]) => name);
  const seen = series.filter((k) => !pick.hide[k]);
  const bars = answer.bars.map((bar) => {
    const parts = partsOf(bar);
    const known = seen.filter((k) => k in parts);
    const sum = known.length ? known.reduce((n, k) => n + parts[k], 0) : null;
    const none = !bar.total ? 'no numbers' : usd && !Object.keys(parts).length ? 'no price' : 'nothing shown';
    const split = bar.total ? splitText(bar.total.paidNano, bar.total.listNano) : 'no numbers';
    return { parts, known, sum, split, title: TITLE[pick.bar](bar.from), label: LABEL[pick.bar](bar.from), text: sum === null ? none : amount(sum) };
  });
  const max = Math.max(1e-9, ...bars.map((b) => b.sum ?? 0));
  const at = pick.at === null || pick.at >= bars.length ? bars.length - 1 : pick.at;
  const every = pick.bar === 'hour' ? 3 : pick.bar === '12h' ? 2 : 1;
  const columns = bars.map((b, i) => `<li class="${i === at ? 'at' : ''}"><button data-act="barat" data-i="${i}" id="bar-${i}" aria-pressed="${i === at}" aria-label="${b.title}: ${b.text}" title="${b.title}: ${b.text}">
        ${b.sum === null ? '<span class="stack sub" style="border-bottom-style:dashed;text-align:center">–</span>'
    : `<span class="stack" style="height:${(b.sum / max) * 100}%">${b.known.map((k) => `<i class="s${series.indexOf(k)}" style="flex-grow:${b.parts[k]}"></i>`).join('')}</span>`}<span class="d">${(bars.length - 1 - i) % every ? '' : b.label}</span></button></li>`).join('');
  const marked = bars[at];
  return `<p class="sub">${spanSplit(answer)} for ${SPAN[pick.bar]}.</p>
        <p class="readout"><span class="v">${marked.title}: ${usd ? marked.split : marked.text}</span></p>
        <div class="legend">${series.map((k, i) => `<button data-act="series" data-v="${k}" aria-pressed="${!pick.hide[k]}"><i class="s${i}" aria-hidden="true"></i>${k} <span class="sub">${k in marked.parts ? amount(marked.parts[k]) : '–'}</span></button>`).join('')}</div>
        <p class="axis sub">top of chart: ${amount(max)}</p><ol class="chart">${columns}</ol>
        <p class="sub">${usd ? `Paid money only: what the pay-per-use calls cost. Account use is not in these bars; its list price is shown apart and never added.${unpriced(answer)}` : 'Most of it is re-reading text the model has already seen.'}${answer.bars.some((bar) => !bar.total) ? ' A dash means there are no numbers for that time.' : ''}${pick.bar === 'day' || pick.bar === 'week' ? ` A day here is a day as Frank counts it: it starts at ${hourOf(answer.today.from)} your time.` : ''}</p>`;
}

// The models with no price in any bar, the most used first.
function unpriced(answer) {
  const calls = {};
  const priced = new Set();
  for (const m of answer.bars.flatMap((bar) => bar.models)) {
    if (m.costNano !== null) priced.add(m.model);
    calls[m.model] = (calls[m.model] ?? 0) + m.calls;
  }
  const names = Object.keys(calls).filter((m) => !priced.has(m)).sort((a, b) => calls[b] - calls[a]).map((m) => esc(modelName(m)));
  return names.length ? ` There is no price for ${list(names)}, so ${names.length === 1 ? 'it is' : 'they are'} not in these bars.` : '';
}

// ---------- today ----------
// The figures of a usage row: its calls, its paid money, and what its account calls would cost at list price.
const FIGURES = [
  { head: 'calls', width: '7ch', num: true, cell: (r) => r.calls.toLocaleString('en-NZ') },
  { head: 'paid', width: '10ch', num: true, cell: (r) => money(dollars(r.paidNano)) },
  { head: 'list (account)', width: '12ch', num: true, cell: (r) => money(dollars(r.listNano)) },
];
const pct = (p) => (p < 10 ? `${p.toFixed(1)}%` : `${Math.round(p)}%`);
// Account use as `account_use_summary` words it: a window with a reading as `5h 3.2% est`, one without as `1.2B tok`.
function useText(uses = [], tokens = 0) {
  if (!uses.length) return tokens ? `${tokenText(tokens)} tok` : '–';
  return uses.map((u) => {
    const tok = `${tokenText(u.tokens)} tok`;
    const windows = [['5h', u.fiveHour], ['wk', u.weekly]];
    const parts = windows.every(([, w]) => !w) ? [tok] : windows.map(([label, w]) => (w ? `${label} ${pct(w.percent)} est` : `${label} ${tok}`));
    return `${uses.length > 1 ? `${esc(u.account)}: ` : ''}${parts.join(', ')}`;
  }).join('; ');
}
const USE = { head: 'account use', width: 'minmax(0,1.3fr)', cls: 'use', cell: (r) => useText(r.accountUse, r.accountTokens) };

// A usage table: a name, then one column per figure. `sub` and `right` go in its heading.
function table({ title, sub = '', first, columns, rows, none, right = '' }) {
  const grid = `grid-template-columns:minmax(0,1fr) ${columns.map((c) => c.width).join(' ')}`;
  const cell = (c, text) => `<span class="${[c.num ? 'num' : '', c.cls ?? ''].filter(Boolean).join(' ')}">${text}</span>`;
  const heading = `<li class="models-h" style="${grid}"><span>${first}</span>${columns.map((c) => cell(c, c.head)).join('')}</li>`;
  const body = rows.length
    ? rows.map(([name, row]) => `<li style="${grid}"><span>${name}</span>${columns.map((c) => cell(c, c.cell(row))).join('')}</li>`).join('')
    : `<li style="${grid}"><span>${none}</span>${columns.map((c) => cell(c, '')).join('')}</li>`;
  return `<section>${head(title, sub, right)}<ul class="models">${heading}${body}</ul></section>`;
}

// Each provider's name as the allowances name it; any other key is shown as it is.
const PROVIDER = { anthropic: 'Claude', chatgpt: 'ChatGPT', opencode: 'OpenCode', xai: 'xAI' };

// What the span's calls spent, by provider.
function byProvider(answer) {
  const rows = [...answer.providers].sort((a, b) => b.calls - a.calls).map((p) => [esc(PROVIDER[p.provider] ?? p.provider), p]);
  return table({ title: 'BY PROVIDER', sub: SPAN[pick.bar], first: 'provider', columns: [...FIGURES, USE], rows, none: 'No numbers for this span' });
}

function today(answer) {
  const most = (a, b) => b.calls - a.calls;
  const models = [...answer.today.models].sort(most).map((m) => [esc(modelName(m.model)), m]);
  const split = answer.today.total ? `<p class="sub">Today: ${splitText(answer.today.total.paidNano, answer.today.total.listNano)}.</p>` : '';
  return split
    + table({ title: 'TODAY BY MODEL', first: 'model', columns: [...FIGURES, USE], rows: models, none: 'No numbers yet today', right: '<a class="more" href="#setup">which model does which job →</a>' });
}

// ---------- projects ----------
const PROJ_COLS = [
  { key: 'project', head: 'project', width: 'minmax(0,1fr)', cell: (p) => (p.project === null ? 'Other' : pn(p.project)) },
  { key: 'paid', head: 'paid', width: '10ch', num: true, title: 'money really paid', cell: (p) => money(dollars(p.paidNano)) },
  { key: 'list', head: 'account use', width: '11ch', num: true, title: 'account use at list price', cell: (p) => money(dollars(p.listNano)) },
  { key: 'tokens', head: 'tokens', width: '8ch', num: true, cell: (p) => tokenText(p.tokens) },
  { key: 'jobs', head: 'jobs', width: '7ch', num: true, cell: (p) => `<span title="${p.finished} finished">${p.jobs}</span>` },
  { key: null, head: 'per finished job', width: '12ch', num: true, title: 'paid per finished job', cell: (p) => (p.costPerFinishedPaidNano == null ? '–' : money(dollars(p.costPerFinishedPaidNano))) },
];
const PROJ_VAL = { project: (p) => p.project ?? '', paid: (p) => p.paidNano, list: (p) => p.listNano, tokens: (p) => p.tokens, jobs: (p) => p.jobs };

// One of the two small tables under an open project row: name, calls, paid, list, tokens.
function breakdown(title, items, labelOf) {
  const cols = 'grid-template-columns:minmax(0,1fr) 6ch 9ch 9ch 7ch';
  const grid = `display:grid;gap:var(--s2);align-items:center;padding:var(--s1) 0;border-top:1px solid var(--line)`;
  const nums = (r) => `<span class="num">${r.calls}</span><span class="num">${money(dollars(r.paidNano))}</span><span class="num">${money(dollars(r.listNano))}</span><span class="num">${tokenText(r.tokens)}</span>`;
  const body = items.length ? items.map((r) => `<li style="${cols};${grid}"><span>${esc(labelOf(r))}</span>${nums(r)}</li>`).join('')
    : `<li style="${cols};${grid}"><span class="sub">none</span></li>`;
  return `<div class="proj-break"><p class="sub">${title}</p><ul style="list-style:none;margin:0;padding:0">
    <li class="models-h" style="${cols};${grid};border-top:0"><span>name</span><span class="num">calls</span><span class="num">paid</span><span class="num">list</span><span class="num">tokens</span></li>${body}</ul></div>`;
}

function projectsTable() {
  const right = toggle('projspan', pick.proj, [['day', 'Today'], ['week', 'This week'], ['month', 'This month']], 'Project span');
  const answer = projSpent[pick.proj];
  const note = '<p class="sub">Paid money and account use at list price are never added together.</p>';
  let body;
  if (answer?.projects) {
    const { rows: all, total: t } = answer.projects;
    const dir = pick.up ? 1 : -1;
    const val = PROJ_VAL[pick.sort] ?? PROJ_VAL.paid;
    const rows = [...all].sort((a, b) => {
      if ((a.project === null) !== (b.project === null)) return a.project === null ? 1 : -1;
      const cmp = pick.sort === 'project' ? String(val(a)).localeCompare(String(val(b))) : (val(a) ?? 0) - (val(b) ?? 0);
      return cmp * dir;
    });
    const grid = `grid-template-columns:${PROJ_COLS.map((c) => c.width).join(' ')}`;
    const btn = 'background:none;border:0;padding:0;font:inherit;color:inherit;cursor:pointer;text-align:inherit';
    const heading = `<li class="models-h" style="${grid}">${PROJ_COLS.map((c) => {
      const label = c.key
        ? `<button data-act="projsort" data-v="${c.key}" style="${btn}" aria-pressed="${pick.sort === c.key}" title="${c.title ?? c.head}">${c.head}${pick.sort === c.key ? (pick.up ? ' ↑' : ' ↓') : ''}</button>`
        : `<span title="${c.title ?? c.head}">${c.head}</span>`;
      return `<span class="${c.num ? 'num' : ''}">${label}</span>`;
    }).join('')}</li>`;
    const line = (p, key, isTotal = false) => {
      const isOpen = !isTotal && pick.open === key;
      const cells = isTotal
        ? [`Total`, money(dollars(t.paidNano)), money(dollars(t.listNano)), tokenText(t.tokens), String(t.jobs ?? rows.reduce((n, r) => n + (r.jobs ?? 0), 0)), '–']
        : PROJ_COLS.map((c) => c.cell(p));
      return `<li class="${isTotal ? 'total-row' : 'proj-row'}" style="${grid}"${isTotal ? '' : ` tabindex="0" role="button" data-act="projopen" data-v="${esc(key)}" aria-expanded="${isOpen}"`}>${cells.map((text, i) => `<span class="${PROJ_COLS[i].num ? 'num' : ''}">${text}</span>`).join('')}</li>`;
    };
    const detail = (p, key) => (pick.open !== key ? ''
      : `<li class="proj-detail" style="${grid}"><div style="grid-column:1/-1;display:grid;gap:var(--s4);grid-template-columns:repeat(auto-fit,minmax(300px,1fr))">${breakdown('BY ROLE', p.roles ?? [], (r) => r.role)}${breakdown('BY MODEL', p.models ?? [], (m) => modelName(m.model))}</div></li>`);
    body = rows.length
      ? `<ul class="models projects-t">${heading}${rows.map((p) => { const key = p.project === null ? '__other' : p.project; return line(p, key) + detail(p, key); }).join('')}${t ? line(null, '__total', true) : ''}</ul>`
      : '<p class="sub">No numbers for this span</p>';
  } else {
    body = answer?.error ? `<p class="bad">${esc(answer.error)}</p>` : '<p class="sub">Adding it up…</p>';
  }
  return `<section class="proj-costs">${head('PROJECTS', PROJ_SPAN[pick.proj], right)}${body}${note}</section>`;
}

// Fetches the bars of the size he picked. The allowances never wait for them.
async function fetchBars(ctx) {
  const span = pick.bar;
  if (!showing() || loading[span]) return;
  abortBars();
  const controller = new AbortController();
  current = { controller, span };
  loading[span] = true;
  const timer = setTimeout(() => {
    if (current?.controller !== controller || !showing()) return;
    slow[span] = true;
    ctx.redraw();
  }, SLOW_MS);
  ctx.redraw();
  try {
    const answer = await ctx.get('costs', { span }, { signal: controller.signal, headers: { 'X-Frank-Cancel': '1' } });
    if (!controller.signal.aborted) spent[span] = answer;
  } catch (e) {
    if (controller.signal.aborted || e?.name === 'AbortError') return;
    const error = e?.message || 'Frank could not load the costs. Try again.';
    if (spent[span]?.bars) spent[span].error = error;
    else spent[span] = { error };
  } finally {
    clearTimeout(timer);
    if (current?.controller === controller) {
      clearBars();
      if (showing()) ctx.redraw();
    }
  }
}

function clearBars() {
  delete loading[current.span];
  delete slow[current.span];
  current = null;
}

function abortBars() {
  if (!current) return;
  current.controller.abort();
  clearBars(); // a quick switch back can start again before the aborted fetch settles
}

const showing = () => location.hash.startsWith('#costs');
window.addEventListener('hashchange', () => { if (!showing()) abortBars(); });
window.addEventListener('pagehide', abortBars);
window.addEventListener('beforeunload', abortBars);

// Fetches the projects table for the span he picked, apart from the bars and allowances.
async function fetchProjects(ctx) {
  const span = pick.proj;
  try {
    projSpent[span] = await ctx.get('costs', { projects: span });
  } catch (e) {
    if (!projSpent[span]?.projects) projSpent[span] = { error: e.message };
  }
  if (showing()) ctx.redraw();
}

// Once a minute while the page is open and in sight. The numbers change in place; what he marked stays.
function refreshLater(ctx, data) {
  clearTimeout(again);
  again = setTimeout(async () => {
    if (!showing() || document.hidden) return;
    try {
      Object.assign(data, await ctx.get('costs'));
    } catch {
      // the old numbers stay, and the banner says there is no connection
    }
    fetchBars(ctx);
    fetchProjects(ctx);
    refreshLater(ctx, data);
  }, REFRESH_MS);
}

function choose(ctx, change) {
  Object.assign(pick, change);
  ctx.redraw();
}

export default {
  name: 'costs',
  load: async (ctx) => {
    fetchBars(ctx);
    fetchProjects(ctx);
    const data = Object.assign(held, await ctx.get('costs'));
    refreshLater(ctx, data);
    return data;
  },
  // the frame puts this in the wide window's right column; a page with nothing to say returns ''
  column: (ctx, data) => columnAccounts(data ?? held),
  view: (ctx, data) => {
    const answer = spent[pick.bar];
    const wait = `<p class="sub">${slow[pick.bar] ? SLOW : ADDING}</p>`;
    return `<div class="costs">
      <p class="headline">${data ? headline(data) : '…'}</p>
      <section>${head('ALLOWANCE', 'what is left, and when it runs out')}<ul class="accts">${data ? data.allowances.map(allowance).join('') : ''}</ul></section>
      <section>${head('OVER TIME', SPAN[pick.bar])}
        <div class="controls">${toggle('cost', pick.cost, [['money', 'Paid'], ['tokens', 'Tokens']], 'Measure')}<span class="sub">one bar is</span>${toggle('bar', pick.bar, [['hour', 'an hour'], ['12h', '12 hours'], ['day', 'a day'], ['week', 'a week']], 'One bar is')}</div>
        ${answer?.error ? `<p class="bad">${esc(answer.error)}</p>` : ''}
        ${answer?.bars ? chart(answer) : (answer?.error ? '' : wait)}
        ${loading[pick.bar] && (answer?.bars || answer?.error) ? wait : ''}</section>
      ${answer?.bars ? byProvider(answer) : ''}${projectsTable()}${answer?.bars ? today(answer) : ''}</div>`;
  },
  act: {
    cost: (el, ctx) => choose(ctx, { cost: el.dataset.v, hide: {} }),
    projspan: (el, ctx) => {
      choose(ctx, { proj: el.dataset.v });
      fetchProjects(ctx);
    },
    projsort: (el, ctx) => {
      const sort = el.dataset.v;
      choose(ctx, sort === pick.sort ? { up: !pick.up } : { sort, up: sort === 'project' });
    },
    projopen: (el, ctx) => {
      if (window.event?.target?.closest?.('a')) return;
      const key = el.dataset.v;
      choose(ctx, { open: pick.open === key ? null : key });
    },
    bar: (el, ctx) => {
      choose(ctx, { bar: el.dataset.v, at: null });
      fetchBars(ctx);
    },
    barat: (el, ctx) => choose(ctx, { at: Number(el.dataset.i) }),
    series: (el, ctx) => choose(ctx, { hide: { ...pick.hide, [el.dataset.v]: !pick.hide[el.dataset.v] } }),
  },
};

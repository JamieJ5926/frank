// The left bar of a wide window: the pages, the projects and what he opened last. On a phone the list of projects is
// the bottom bar's Projects. A project says how many things wait for him, or with none shows a dot when it has
// something he has not seen.
import { esc, colour, money } from './lib.js';
import { loadFeed, newest } from './feed.js';

const SEEN_KEY = 'frankPortalSeen';

// project key -> when he last had its page open, or when the list first showed it
const seen = (() => {
  try {
    return JSON.parse(localStorage.getItem(SEEN_KEY)) ?? {};
  } catch {
    return {}; // storage is off: dots last this visit
  }
})();
const keep = () => {
  try {
    localStorage.setItem(SEEN_KEY, JSON.stringify(seen));
  } catch {
    // storage is off
  }
};

/// He has a project's page open.
export const visit = (key) => {
  seen[key] = Date.now();
  keep();
};

const mark = (p, at) => {
  if (p.waiting) return `<span class="badge" aria-label="${p.waiting} waiting for you">${p.waiting}</span>`;
  return at > seen[p.key] ? '<span class="dot" role="img" aria-label="something new"></span>' : '';
};

const BAR_KEY = 'frankPortalRail';
const RECENT = 5;
const bar = (() => {
  try {
    return { recent: [], shut: {}, ...JSON.parse(localStorage.getItem(BAR_KEY)) };
  } catch {
    return { recent: [], shut: {} }; // storage is off
  }
})();
const keepBar = () => {
  try {
    localStorage.setItem(BAR_KEY, JSON.stringify(bar));
  } catch {
    // storage is off
  }
};
const drawFold = () => {
  document.documentElement.dataset.rail = bar.folded ? 'folded' : '';
  const button = document.getElementById('railFold');
  button.textContent = bar.folded ? '›' : '‹';
  button.setAttribute('aria-label', bar.folded ? 'Open the left bar' : 'Fold the left bar away');
  button.setAttribute('aria-expanded', String(!bar.folded));
};
drawFold();

/// Folds the left bar to its marks, or opens it again.
export const foldRail = () => {
  bar.folded = !bar.folded;
  keepBar();
  drawFold();
};

/// Folds or opens one section of the left bar.
export const foldSection = (name) => {
  bar.shut[name] = !bar.shut[name];
  keepBar();
};

/// A post or a piece of research he opened, newest first.
export const keepOpened = (addr, title) => {
  bar.recent = [{ addr, title }, ...bar.recent.filter((r) => r.addr !== addr)].slice(0, RECENT);
  keepBar();
};

// The projects in the order the program gives, the parked ones last.
const projectLines = (projects, here) => {
  const unknown = projects.filter((p) => seen[p.key] === undefined);
  for (const p of unknown) seen[p.key] = Date.now();
  if (unknown.length) keep();
  const at = newest();
  const line = (p) => `<li${p.parked ? ' class="parked"' : ''}><a href="#project/${encodeURIComponent(p.key)}" title="${esc(p.name)}" aria-current="${p.key === here ? 'page' : 'false'}" style="--p:${esc(colour(p))}"><span class="sw" aria-hidden="true"></span><span class="nm">${esc(p.name)}</span>${p.parked ? '<span class="sub">parked</span>' : ''}${p.paidTodayNano > 0 ? `<span class="cost sub" title="paid today">${money(p.paidTodayNano / 1e9)}</span>` : ''}${mark(p, at[p.key])}</a></li>`;
  return [...projects.filter((p) => !p.parked), ...projects.filter((p) => p.parked)].map(line).join('');
};

const section = (name, title, hint, items) => (items
  ? `<section class="rail-s ${name}"><button class="rail-h" data-act="railsec" data-v="${name}" aria-expanded="${!bar.shut[name]}"><span>${title}</span>${hint}<span class="chev" aria-hidden="true">${bar.shut[name] ? '▸' : '▾'}</span></button>${bar.shut[name] ? '' : `<ul>${items}</ul>`}</section>`
  : '');

/// The left bar. `at` says which page and project are on screen.
export const rail = (projects, at) => {
  const pages = [['home', 'Home', '⌂', '#home', '1'], ['chat', 'Chat', '›_', at.chat, '3'], ['agents', 'Agents', '●', '#agents', '4'],
    ['costs', 'Costs', '▮', '#costs', '5'], ['research', 'Research', '≡', '#research', ''], ['setup', 'Machine', '⚙', '#setup', '6']];
  const page = ([k, label, icon, href, key]) => {
    const badge = k === 'home' && at.waiting ? `<span class="badge" aria-label="${at.waiting} to answer">${at.waiting}</span>` : '';
    return `<li><a href="${href}" title="${label}" aria-current="${at.page === k ? 'page' : 'false'}"><span class="ico" aria-hidden="true">${icon}</span><span class="nm">${label}</span>${badge}${key ? `<kbd aria-hidden="true">${key}</kbd>` : ''}</a></li>`;
  };
  const recent = bar.recent.map((r) => `<li><a href="#${esc(r.addr)}" title="${esc(r.title)}"><span class="nm">${esc(r.title)}</span></a></li>`).join('');
  return `<ul class="rail-pages">${pages.map(page).join('')}</ul>
    ${section('projects', 'PROJECTS', '<kbd aria-hidden="true">2</kbd>', projectLines(projects, at.project))}${section('recent', 'RECENT', '', recent)}
    <div class="old-page"><a href="/classic" title="Old page"><span class="ico" aria-hidden="true">↗</span><span class="nm">Old page</span></a></div>`;
};

/// The phone's list of projects.
export const side = (projects) => `<nav class="side" aria-label="Projects"><ul><li><a href="#home" style="--p:var(--accent)"${location.hash.startsWith('#projects') ? '' : ' aria-current="page"'}><span class="sw" aria-hidden="true"></span><span class="nm">Home</span></a></li>
    ${projectLines(projects)}</ul></nav>`;

export default {
  name: 'projects',
  show: () => ['home'],
  also: ['calls', 'posts'],
  rows: (ctx) => ctx.reload(),
  load: async (ctx) => {
    await loadFeed(ctx);
    return ctx.get('projects');
  },
  view: (ctx, data) => (data ? `<div class="projects-page">${side(data)}</div>` : ''),
};

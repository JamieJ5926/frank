// The machine and settings page: machines, model jobs, settings and the phone together. Each part is its
// owner's module. It is loaded and drawn on its own, so one that fails says so and the others still work.
import { esc, head } from './lib.js';
import machines from './machines.js';
import models from './models.js';
import settings from './settings.js';
import phone from './phone.js';

// [the part's data name, its section on the page, its label, its module]
const PARTS = [
  ['machines', 'machines', 'Machines', machines],
  ['models', 'jobs', 'Model jobs', models],
  ['settings', 'settings', 'Settings', settings],
  ['phone', 'phone', 'Phone', phone],
];

const failed = (id, label, message) =>
  `<section id="${id}">${head(esc(label.toUpperCase()))}<p class="lv warm">${esc(message)}</p></section>`;

function draw(ctx, data, [name, id, label, part]) {
  if (data.errors[name]) return failed(id, label, data.errors[name]);
  try {
    return part.view(ctx, data[name]);
  } catch (e) {
    return failed(id, label, `This part could not be drawn: ${e.message}`);
  }
}

// A live row of the machines part goes into that part's own rows.
function machineRows(ctx, set, gone) {
  const part = ctx.data.machines;
  if (!Array.isArray(part?.rows)) return;
  part.rows = part.rows.filter((r) => !gone.includes(r.id));
  for (const [id, row] of Object.entries(set)) {
    const at = part.rows.findIndex((r) => r.id === id);
    if (at >= 0) part.rows[at] = { ...row, id };
    else part.rows.push({ ...row, id });
  }
  ctx.redraw();
}

export default {
  name: 'setup',
  show: () => ['machines', 'settings'],
  also: ['models', 'phone'],

  // data: { machines, models, settings, phone, errors: { <part>: message } }
  async load(ctx) {
    const data = { errors: {} };
    await Promise.all(PARTS.map(async ([name, , , part]) => {
      try {
        data[name] = await part.load?.(ctx);
      } catch (e) {
        data.errors[name] = e.message;
      }
    }));
    return data;
  },

  view(ctx, data) {
    return `<div class="setup"><div class="tags" role="group" aria-label="On this page">${PARTS.map(([, id, label]) => `<button data-act="jump" data-id="${id}">${label}</button>`).join('')}</div>
      ${PARTS.map((part) => draw(ctx, data, part)).join('')}
      <p class="old-page"><a href="/classic">Old page</a></p></div>`;
  },

  // The settings part has one row, the settings file's time: a newer one means it was changed somewhere else.
  rows(ctx, set, gone) {
    if (!ctx.data) return;
    if (!set.settingsFile) machineRows(ctx, set, gone);
    else if (set.settingsFile.stamp !== ctx.data.settings?.stamp) settings.refresh(ctx);
  },

  act: {
    jump: (el) => document.getElementById(el.dataset.id)?.scrollIntoView(),
  },
};

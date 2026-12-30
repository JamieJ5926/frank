// The model jobs part of the setup page: a job per row with its choice of model.
// setup.js loads it into data.models, puts its view on the page and takes its actions.
// Ported from the mock-up's setup screen.
import { esc, head, toast, openSheet, closeOverlay } from './lib.js';

const was = new Map(); // role -> the model it had before his last change here
let asking = null; // the change the open question is about

const jobOf = (ctx, role) => ctx.data.models.jobs.find((j) => j.role === role);
const nextOne = (job, model) => `The next ${job.mainChat ? 'chat you start' : 'one to start'} uses ${model}.`;

// Sends one change and draws what Frank read back.
async function send(ctx, job, model) {
  const before = job.model;
  const answer = await ctx.send('setModel', { role: job.role, model });
  if (answer) {
    const list = ctx.data.models.jobs;
    const at = list.findIndex((j) => j.role === answer.job.role);
    if (at >= 0) list[at] = answer.job;
    if (was.get(job.role) === answer.job.model) was.delete(job.role);
    else if (!was.has(job.role) && before) was.set(job.role, before);
    toast(nextOne(answer.job, answer.job.model));
  }
  ctx.redraw();
}

// The main chat asks once first; any other job changes at once.
function change(ctx, job, model) {
  if (!job.mainChat) return send(ctx, job, model);
  asking = { role: job.role, model };
  openSheet(`<h2 class="v">${esc(job.name)}</h2><p>Change the model you talk to from <b>${esc(job.model || 'none')}</b> to <b>${esc(model)}</b>?</p>
    <p>${esc(nextOne(job, model))} The chat you are in keeps its own.</p>
    <p><button class="btn" data-act="modelYes">Change it</button> <button class="btn" data-act="close">Leave it</button></p>`, job.name);
  document.querySelector('#overlay [data-act=close]').focus();
}

function choice(job, models) {
  if (job.fixed) return `<span class="sub">${job.model ? `${esc(job.model)}. ` : ''}${esc(job.fixed)}</span>`;
  const ids = models.filter((m) => !m.why).map((m) => m.id);
  // the model it has stays in the list, also when its account has gone
  if (job.model && !ids.includes(job.model)) ids.unshift(job.model);
  const none = job.model ? '' : '<option value="" selected>none</option>';
  return `<select data-input="modelPick" data-role="${esc(job.role)}" id="role-${esc(job.role)}" aria-label="Model for ${esc(job.name)}">${none}${ids.map((id) => `<option value="${esc(id)}"${id === job.model ? ' selected' : ''}>${esc(id)}</option>`).join('')}</select>`;
}

function row(job, models) {
  const why = models.find((m) => m.id === job.model)?.why;
  const also = job.also.length ? ` Also used by: ${job.also.join(', ')}.` : '';
  const think = job.thinking ? `${job.thinking}${job.thinkingDefault ? '' : ', set by you'}` : 'as usual';
  const old = was.get(job.role);
  const spare = job.fallback.length ? job.fallback.map(esc).join(',<wbr> ') : 'none';
  return `<li class="role" data-row="model:${esc(job.role)}"><span><span class="v">${esc(job.name)}</span><span class="sub">${esc(job.what + also)}</span>${why ? `<span class="lv warm">Can’t run now: ${esc(why)}.</span>` : ''}${job.modelDefault ? '<span class="sub">The default model.</span>' : ''}</span>
    ${choice(job, models)}
    <span class="think"><span class="lbl">thinking </span>${esc(think)}</span><span class="spare"><span class="lbl">if it runs out: </span>${spare}</span>
    ${old ? `<span class="role-undo">${esc(nextOne(job, job.model))} <button class="link" data-act="modelUndo" data-role="${esc(job.role)}">Undo</button></span>` : ''}</li>`;
}

export default {
  name: 'models',
  load: (ctx) => ctx.get('models'),

  view(ctx, data) {
    const out = data.models.filter((m) => m.why);
    const list = (jobs) => `<ul class="roles"><li class="role role-h" aria-hidden="true"><span>job</span><span>model</span><span>thinking</span><span>if it runs out</span></li>${jobs.map((j) => row(j, data.models)).join('')}</ul>`;
    const spares = data.jobs.filter((j) => j.spare);
    return `<section id="jobs">${head('WHICH MODEL DOES WHICH JOB')}${list(data.jobs.filter((j) => !j.spare))}
      ${spares.length ? `<h3 class="set-g">Spares</h3>${list(spares)}` : ''}
      <p class="sub">A change is used by the next agent that starts. Agents already working keep theirs.</p>
      ${out.length ? `<details id="models-out"><summary>${out.length} ${out.length === 1 ? 'model' : 'models'} you can’t choose</summary><ul>${out.map((m) => `<li class="sub">${esc(m.id)}: ${esc(m.why)}</li>`).join('')}</ul></details>` : ''}</section>`;
  },

  act: {
    modelYes(el, ctx) {
      closeOverlay();
      const job = jobOf(ctx, asking.role);
      if (job) send(ctx, job, asking.model);
    },
    modelUndo(el, ctx) {
      const job = jobOf(ctx, el.dataset.role);
      if (job) change(ctx, job, was.get(job.role));
    },
  },

  input: {
    modelPick(el, ctx) {
      const job = jobOf(ctx, el.dataset.role);
      const { value } = el;
      // the list shows the saved model until Frank has taken the new one
      el.value = job.model;
      el.blur();
      if (value && value !== job.model) change(ctx, job, value);
    },
  },
};

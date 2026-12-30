// The phone part of the setup page: whether the phone can open this page, who is signed in, and how to sign in.
// setup.js loads it into data.phone, puts its view on the page and takes its actions.
import { esc, ago, head } from './lib.js';

// What each state means to him. a is the address, already escaped.
const LINE = {
  unsafe: () => ['hot', 'Not safe. Tailscale is passing this page on in a way that may let others in without signing in. Ask Frank to turn it off now.'],
  off: () => ['', 'Off. Only this Mac can open the page.'],
  notRunning: () => ['warm', 'Tailscale is not running on the Mac.'],
  signedOut: () => ['warm', 'Tailscale is signed out on the Mac.'],
  notServed: () => ['warm', 'On, but Tailscale is not passing the page to your phone yet.'],
  nameMissing: () => ['warm', 'On, but the page does not know its own Tailscale name yet, so it refuses your phone.'],
  on: (a) => ['ok', `On, open <a href="${a}">${a}</a>`],
};

function steps(phone) {
  const address = esc(phone.address);
  return `<ol class="sub">
      <li>1. On the phone, with Tailscale on, open <span class="v">${address}</span> <button class="link" data-act="copy" data-text="${address}">copy</button></li>
      <li>2. Tap Share, then Add to Home Screen, and open Frank from there.</li>
      <li>3. On the Mac, type <code>${esc(phone.codeCommand)}</code> <button class="link" data-act="copy" data-text="${esc(phone.codeCommand)}">copy</button> and put the code it prints into the phone.</li>
    </ol>`;
}

const device = (d) => `<li class="set" data-row="device:${esc(d.id)}"><span class="set-t"><span class="v">${esc(d.name)}</span><span class="sub">last here ${ago(d.lastSeenMs)}</span></span>
    <button class="btn" data-act="phoneSignOut" data-id="${esc(d.id)}" aria-label="Sign out ${esc(d.name)}">Sign out</button></li>`;

// A request's answer, or the sentence that says why there is none, so one failure leaves the rest of the page standing.
const answer = (request) => request.then((value) => ({ value }), (e) => ({ error: e.message }));

export default {
  name: 'phone',

  async load(ctx) {
    const [phone, signedIn] = await Promise.all([answer(ctx.get('phone')), answer(ctx.get('sign-in'))]);
    return { phone, signedIn };
  },

  view(ctx, data) {
    if (!data) return '';
    const { phone, signedIn } = data;
    const [level, line] = phone.error ? ['warm', esc(phone.error)] : LINE[phone.value.state](esc(phone.value.address));
    const devices = signedIn.value?.devices ?? [];
    const list = signedIn.error ? `<p class="lv warm">${esc(signedIn.error)}</p>`
      : devices.length ? `<ul>${devices.map(device).join('')}</ul>` : '<p class="sub">No phone is signed in.</p>';
    return `<section id="phone">${head('ON YOUR PHONE')}<p class="lv ${level}">${line}</p>
      ${phone.value?.state === 'on' ? steps(phone.value) : ''}${list}</section>`;
  },

  act: {
    async phoneSignOut(el, ctx) {
      const { id } = el.dataset;
      const { signedIn } = ctx.data.phone;
      el.disabled = true;
      if (await ctx.send('signOut', { device: id })) {
        signedIn.value.devices = signedIn.value.devices.filter((d) => d.id !== id);
      }
      el.disabled = false;
      ctx.redraw();
    },
  },
};

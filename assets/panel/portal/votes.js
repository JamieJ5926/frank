// The two arrows on a post. A tab that shows them spreads this file's `act` into its own.
import { esc } from './lib.js';

// what a vote says, in a few words; a kind that is not here has no arrows
const WORDS = {
  try: ['More like this', 'Fewer like this'], done: ['More like this', 'Not wanted'], problem: ['Fix this first', 'Leave it for now'],
  research: ['More like this', 'Not useful'], mockup: ['More like this', 'Not useful'], note: ['Keep this handy', 'Out of date'],
};
const ARROWS = [['up', '▲'], ['down', '▼']];

const drawn = new Map(); // post id -> the post as last drawn, holding what Frank last said
const sending = new Map(); // post id -> the vote on its way: 'up', 'down' or null
const standing = (post) => (sending.has(post.id) ? sending.get(post.id) : post.votes.mine);

export function votes(ctx, post) {
  const words = WORDS[post.kind];
  if (!words) return '';
  drawn.set(post.id, post);
  const mine = standing(post);
  return `<span class="votes" role="group" aria-label="Vote on ${esc(post.title)}">${ARROWS.map(([way, mark], n) =>
    `<button class="vote ${way}" data-act="vote" data-id="${esc(post.id)}" data-v="${way}" aria-pressed="${mine === way}" aria-label="${words[n]}" title="${words[n]}"${ctx.down ? ' disabled' : ''}>${mark}</button>`).join('')}</span>`;
}

// The press shows at once. Presses made while one is on its way are sent after it, so the last one counts.
async function vote(el, ctx) {
  const { id, v } = el.dataset;
  const waiting = sending.has(id);
  sending.set(id, standing(drawn.get(id)) === v ? null : v);
  ctx.redraw();
  if (waiting) return;
  let way;
  do {
    way = sending.get(id);
    // refused: `send` has shown why, and the arrows go back to what Frank last said
    if (!await ctx.send('vote', { post: id, way: way ?? 'none' })) break;
    drawn.get(id).votes.mine = way;
  } while (sending.get(id) !== way);
  sending.delete(id);
  ctx.redraw();
}

export default { name: 'votes', act: { vote } };

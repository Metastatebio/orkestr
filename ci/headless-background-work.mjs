// Background-work controls stay discoverable without mounting a dashboard.
import assert from 'node:assert/strict';
import { A } from './headless-workspace-mock.mjs';
import { createLive } from './headless-live-channel-mock.mjs';
import { visibleClick } from './headless-request-answer-layout.mjs';

const id = n => `00000000-0000-4000-8000-${String(n).padStart(12, '0')}`;

export async function backgroundWork({ page, state, origin }) {
  const taskId = id(5101);
  const goal = { id: id(5100), title: 'Maintain sample coverage', objective: 'Keep the sample current',
    owner: 'owner', owner_authored: true, status: 'active', as_of_ms: Date.now(), revision: 4,
    evidence: [], blockers: [], linked_task_ids: [taskId], last_actor: 'owner' };
  const thread = { conversation: { id: A, title: 'Assistant' }, enrolled: true,
    goals_enabled: true, goals: [goal] };
  const settings = { thread: A, limits: { per_hour: 6, per_day: 24, max_hops: 3 }, writes: [] };
  state.taskCenter = { threads: [thread], iterationSettings: settings, rows: [
    { conversation: thread.conversation, task_id: taskId, task_number: 1, revision: 1,
      state: 'waiting', current_task: 'Verify the next sample', request_ids: [] },
  ] };
  state.ledgerItems = [];
  state.liveChannel = createLive();
  const text = (selector, value) => page.waitForFunction((selector, value) =>
    document.querySelector(selector)?.textContent.includes(value), {}, selector, value);
  const panel = '.background-work-settings';
  const goalSettings = '.background-goal-settings';
  const limitsReads = () => state.requests.filter(call => call === 'GET /api/v2/conversations/:id/ledger/system-limits').length;
  const posts = state.ledgerPosts.length;
  const intakes = state.intakePosts.length;
  const before = limitsReads();

  await page.goto(`${origin}/#conversation/${A}`, { waitUntil: 'domcontentloaded' });
  await page.waitForSelector('#composer');
  await page.click('#more-tabs-toggle');
  const openSettings = await page.waitForFunction(() => [...document.querySelectorAll('.more-item')]
    .find(button => button.textContent === 'Chat settings'));
  await openSettings.asElement().click();
  await page.waitForSelector('form[aria-label="Thread settings"]');
  await page.waitForSelector(`${panel} [data-follow-ups]`, { visible: true });
  assert.equal(await page.evaluate(() => location.hash), `#conversation/${A}/settings`);
  assert.equal(limitsReads(), before + 1, 'opening settings loads the limits once');
  assert.equal(settings.writes.length, 0);
  assert.equal(state.ledgerPosts.length, posts);

  await text(panel, 'Automatic follow-ups on');
  await visibleClick(page, `${panel} [data-follow-ups]`);
  await text(panel, 'Automatic follow-ups off');
  assert.deepEqual(settings.writes.at(-1), { limits: { per_hour: 0, per_day: 0, max_hops: 0 } });
  await page.waitForSelector(`${panel} [data-follow-ups]:not(:disabled)`);
  await visibleClick(page, `${panel} [data-follow-ups]`);
  await text(panel, 'Automatic follow-ups on');
  assert.deepEqual(settings.writes.at(-1), { limits: { per_hour: 3, per_day: 3, max_hops: 3 } });

  await visibleClick(page, '.chat-settings-advanced > summary');
  await text(goalSettings, 'Goal tracking on');
  await visibleClick(page, `${goalSettings} [data-goal-updates]`);
  await text(goalSettings, 'Goal tracking off');
  assert.equal(state.ledgerPosts.length, posts);
  assert.equal(state.intakePosts.length, intakes, 'changing settings does not dispatch work');
}

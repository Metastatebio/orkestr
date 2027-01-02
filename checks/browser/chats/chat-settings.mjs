import assert from 'node:assert/strict';
import { A } from '../mocks/workspace-fixtures.mjs';

export async function chatModelSettings({ page, state, origin }) {
  const path = `/api/v2/conversations/${A}/settings`;
  const prior = state.settings;
  const taskCenter = state.taskCenter;
  const followUps = { thread: A, limits: { per_hour: 6, per_day: 24, max_hops: 3 }, writes: [] };
  state.taskCenter = { threads: [{ conversation: { id: A, title: 'Assistant' }, enrolled: false, goals: [] }],
    rows: [], iterationSettings: followUps };
  const writes = state.settingsPuts.length;
  await page.goto(`${origin}/#conversation/${A}`);
  await page.waitForSelector('#composer');
  await page.waitForSelector('.heading-models', { visible: true });
  await page.click('.heading-models');
  await page.waitForSelector('#settings-model', { visible: true });
  assert.equal(new URL(page.url()).hash, `#conversation/${A}/settings`);
  assert.equal(await page.$eval('#settings-model', model => model.tagName), 'SELECT',
    'the model chip must open a selectable catalog');
  await page.waitForSelector('#settings-model option[value="synthetic-next-model"]');
  assert.ok(state.requests.includes('GET /api/v2/conversations/:id/settings/models'));
  assert.equal(await page.$eval('#settings-model', model => model.value), 'synthetic-model');
  assert.equal(await page.$eval('#settings-model', model => model.disabled), false);
  assert.deepEqual(await page.$$eval('#settings-effort option', options => options.map(o => o.value)),
    ['', 'medium', 'high']);
  await page.select('#settings-model', 'synthetic-next-model');
  await page.waitForSelector('#settings-effort option[value="xhigh"]');
  assert.deepEqual(await page.$$eval('#settings-effort option', options => options.map(o => o.value)),
    ['', 'high', 'xhigh']);
  await page.select('#settings-effort', 'xhigh');
  assert.equal(state.settingsPuts.length, writes, 'selecting a model does not save until confirmed');
  const saved = page.waitForResponse(response => new URL(response.url()).pathname === path && response.request().method() === 'PUT');
  await page.click('form[aria-label="Thread settings"] button[type="submit"]');
  assert.equal((await saved).status(), 200);
  assert.equal(state.settingsPuts.at(-1).model, 'synthetic-next-model');
  assert.equal(state.settingsPuts.at(-1).reasoning_effort, 'xhigh');
  await page.waitForFunction(() => document.querySelector('.heading-models')?.textContent === 'synthetic-next-model · xhigh');

  const settings = '.chat-settings';
  const advanced = `${settings} > details`;
  assert.deepEqual(await page.$$eval(`${settings} > *`, children => children.map(el =>
    el.getAttribute('aria-label') ?? el.querySelector('summary')?.textContent ?? el.textContent)), [
    'Chat settings', 'Name', 'Thread settings', 'Stop', 'Archive', 'Background work settings', 'Advanced',
  ]);
  assert.equal(await page.$eval(advanced, el => el.open), false);
  assert.equal(await page.$(`${settings} #settings-provider, ${settings} #desktop-thread`), null);
  assert.equal(await page.$eval('#settings-goal-footer', field => field.checked), false);
  await page.click('#settings-goal-footer');
  await page.click('#chat-settings-form button[type="submit"]');
  await page.waitForFunction(() => document.querySelector('.settings-status')?.textContent.includes('revision 4'));
  assert.equal(state.settingsPuts.at(-1).goal_footer, true);
  await page.reload({ waitUntil: 'domcontentloaded' });
  await page.waitForSelector('#settings-goal-footer');
  assert.equal(await page.$eval('#settings-goal-footer', field => field.checked), true);
  await page.click('#settings-goal-footer');
  await page.click('#chat-settings-form button[type="submit"]');
  await page.waitForFunction(() => document.querySelector('.settings-status')?.textContent.includes('revision 5'));
  assert.equal(state.settingsPuts.at(-1).goal_footer, false);

  await page.waitForSelector('[data-follow-ups]', { visible: true });
  await page.click('[data-follow-ups]');
  await page.waitForFunction(() => document.querySelector('.background-work-settings')?.textContent.includes('Automatic follow-ups off'));
  assert.deepEqual(followUps.writes, [{ limits: { per_hour: 0, per_day: 0, max_hops: 0 } }]);
  assert.equal(await page.$('[data-goal-updates]'), null);

  await page.click(`${advanced} > summary`);
  await page.waitForSelector(`${advanced}[open] #settings-provider`, { visible: true });
  await page.waitForSelector(`${advanced}[open] #desktop-thread`, { visible: true });
  await page.click(`${advanced} > summary`);
  await page.waitForSelector(`${advanced}:not([open])`);
  assert.doesNotMatch(await page.$eval(settings, section => section.innerText), /Custom model/);

  await renameChat(page, state);
  await archiveChat(page, state);
  state.catalogUnavailable = true;
  await page.reload({ waitUntil: 'domcontentloaded' });
  await page.waitForFunction(() => document.querySelector('#chat-settings-form')?.textContent.includes('Codex catalog unavailable'));
  assert.equal(await page.$eval('#settings-model', field => field.value), 'synthetic-next-model');
  await page.click(`${advanced} > summary`);
  await page.waitForSelector('#settings-custom-model', { visible: true });
  state.catalogUnavailable = false;
  state.taskCenter = taskCenter;
  state.settings = prior;
}

// The chat is renamed with its group, and the page says what WhatsApp did.
async function renameChat(page, state) {
  const profile = state.profile = { puts: [], group: 'changed' };
  const says = text => page.waitForFunction(text =>
    document.querySelector('.chat-name-status')?.textContent === text, {}, text);
  await page.waitForFunction(() => document.querySelector('#settings-name')?.value === 'Assistant');
  await page.focus('#settings-name');
  await page.$eval('#settings-name', field => field.select());
  await page.type('#settings-name', ' Synthetic new name ');
  await page.click('.chat-name button[type="submit"]');
  await says('Chat renamed. The WhatsApp group has the new name.');
  assert.equal(await page.$eval('#settings-name', field => field.value), 'Synthetic new name');
  profile.group = 'refused';
  await page.click('.chat-name button[type="button"]');
  await says("WhatsApp did not accept the group picture. Orkestr's number may not be allowed to change this group.");
  assert.deepEqual(profile.puts, [['/name', { name: 'Synthetic new name' }], ['/group-picture', {}]]);
}

// One confirmation names the chat; a refusal leaves the chat as it is, and a
// double click sends one request.
async function archiveChat(page, state) {
  const section = '.chat-archive';
  const waitText = part => page.waitForFunction((selector, part) =>
    document.querySelector(selector)?.innerText.includes(part), {}, section, part);
  const click = (label, times = 1) => page.evaluate((selector, label, times) => {
    const button = [...document.querySelectorAll(`${selector} button`)].find(b => b.textContent === label);
    for (let i = 0; i < times; i += 1) button.click();
  }, section, label, times);
  const { archive } = state;
  archive.posts.length = 0;
  await waitText('Archive chat');
  await click('Archive chat');
  await waitText("can't be undone in the app");
  assert.match(await page.$eval(section, el => el.innerText), /Archive “Assistant”\? WhatsApp and timers stop/);
  await click('Cancel');
  await waitText('Archive chat');
  assert.equal(archive.posts.length, 0, 'nothing is sent before the confirmation');

  archive.refuse = true;
  await click('Archive chat');
  await waitText('Archive now');
  await click('Archive now');
  await waitText('Synthetic archive refusal');
  await waitText('Archive chat');
  assert.equal(archive.posts.length, 1);
  archive.refuse = false;

  // The answer is lost after Core archived the chat: the page asks again.
  archive.loseAnswer = true;
  await click('Archive chat');
  await waitText('Archive now');
  await click('Archive now');
  await waitText('This chat is archived.');
  assert.equal(archive.posts.length, 2);
  archive.loseAnswer = false;
  archive.ids.clear();
  await page.reload({ waitUntil: 'domcontentloaded' });
  await waitText('Archive chat');

  let release;
  archive.gate = new Promise(resolve => { release = resolve; });
  await click('Archive chat');
  await waitText('Archive now');
  await click('Archive now', 2);
  await waitText('Archiving…');
  assert.deepEqual(await page.$$eval(`${section} button`, buttons => buttons.map(b => b.disabled)), [true, true]);
  release();
  await waitText('This chat is archived.');
  assert.deepEqual(archive.posts, [A, A, A], 'a double click sends one request');
  assert.equal(await page.$(`${section} button`), null, 'the app has no way back');
  // The archived chat stays readable; nothing new starts in it.
  const { origin } = new URL(page.url());
  await page.goto(`${origin}/#conversation/${A}`);
  await page.reload({ waitUntil: 'domcontentloaded' });
  await page.waitForSelector('.chat-archived', { visible: true });
  assert.equal(await page.$('#composer'), null, 'an archived chat has no composer');
  archive.ids.clear();
  archive.gate = undefined;
  await page.goto(`${origin}/#conversation/${A}/settings`);
  await page.reload({ waitUntil: 'domcontentloaded' });
  await page.waitForSelector('#settings-model', { visible: true });
}

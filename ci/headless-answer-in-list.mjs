import assert from 'node:assert/strict';
import { A, B, C } from './headless-workspace-mock.mjs';
import { request } from './headless-needs-you.mjs';
import { pushChanged } from './headless-live-channel-mock.mjs';

const WATCH = '/api/v2/ledger/needs-you';

// The owner answers on the line itself. The line goes when the answer is
// stored, stays with its text when it is not, and goes when he answers elsewhere.
export async function answerInList({ page, state, origin, phone, screenshot }) {
  const approve = request(51, A, 'Assistant', 'approval', 'Send the sample report?', {
    context: 'It goes to 12 sample readers.', action: { digest: 'e'.repeat(64), summary: 'Send version 2 to the sample list' } });
  const second = request(52, A, 'Assistant', 'choice', 'Which sample format?', {
    options: [{ key: 'plain', label: 'Plain text' }, { key: 'table', label: 'Table' }] });
  const words = request(53, B, 'Research notes', 'information', 'What is the sample title?');
  const elsewhere = request(54, C, 'Queued errands', 'review', 'Is the sample result right?');
  const line = item => `.ledger-today [data-request="${item.request.short_ref}"]`;
  const gone = item => page.waitForFunction(selector => !document.querySelector(selector), { timeout: 10000 }, line(item));
  const press = async (item, label) => page.$eval(line(item), (node, label) =>
    [...node.querySelectorAll('button')].find(button => button.textContent === label).click(), label);
  const changed = async () => {
    await page.waitForFunction(path => globalThis.orkestrLive?.current(path), { timeout: 10000 }, WATCH);
    assert.ok(pushChanged(state, WATCH) > 0);
  };
  const sent = () => state.ledgerPosts.filter(post => post.command.kind === 'request.respond');
  state.ledgerItems = [approve, second, words, elsewhere];
  Object.assign(state.taskCenter, { threads: [], stuck: [], running: [] });
  const before = sent().length;
  await page.goto(`${origin}/#ledger`, { waitUntil: 'domcontentloaded' });
  await page.reload({ waitUntil: 'domcontentloaded' });
  await page.waitForSelector(`${line(approve)} .ledger-actions button`, { visible: true });
  assert.match(await page.$eval(line(approve), node => node.textContent), /Send version 2 to the sample list/, 'the exact action is on the line');
  assert.match(await page.$eval(line(approve), node => node.textContent), /It goes to 12 sample readers/, 'and what the decision depends on');
  assert.equal(await page.$(`${line(elsewhere)} :is(button, textarea)`), null, 'a review needs its result, so it is answered in the chat');
  assert.equal(await page.$eval('.ledger-today', view => view.scrollWidth <= view.clientWidth + 1), true);
  if (phone) assert.ok(await page.$$eval('.ledger-today .ledger-actions button', nodes => nodes.every(node => node.getBoundingClientRect().height >= 40)));
  await screenshot('answer');

  // Two fast taps send one answer. The next question of the chat follows.
  await page.$eval(line(approve), node => {
    const button = [...node.querySelectorAll('button')].find(button => button.textContent === 'Approve');
    button.click(); button.click();
  });
  await gone(approve);
  assert.equal(sent().length, before + 1);
  assert.deepEqual(sent().at(-1).command.response, { kind: 'approval', decision: 'approve', action_digest: 'e'.repeat(64) });
  await page.waitForSelector(line(second));
  await press(second, 'Table');
  await gone(second);
  assert.deepEqual(sent().at(-1).command.response, { kind: 'choice', option: 'table' });

  // A lost send keeps the line and the text; sending again repeats the same command.
  await page.type(`${line(words)} textarea`, 'Sample title');
  state.ledgerLoseNext = true;
  await press(words, 'Send');
  await page.waitForFunction(selector => document.querySelector(selector)?.textContent.includes('Not sent.'), {}, line(words));
  assert.equal(await page.$eval(`${line(words)} textarea`, node => node.value), 'Sample title');
  await screenshot('not-sent');

  // A changed question is shown first and needs a second look; the text stays.
  words.request.revision = 2;
  words.request.question = 'What is the new sample title?';
  words.request.delivery = 'in_reply';
  await changed();
  await page.waitForFunction(selector => !document.querySelector(selector), {}, `${line(words)} textarea`);
  // Its original message is known now: the text and the second look are still there.
  words.request.delivery = 'web_only';
  await changed();
  await page.waitForSelector(`${line(words)} textarea`);
  assert.equal(await page.$eval(`${line(words)} textarea`, node => node.value), 'Sample title');
  await page.waitForFunction(selector => document.querySelector(selector)?.textContent.includes('What is the new sample title?'), {}, line(words));
  assert.equal(await page.$eval(`${line(words)} [type=submit]`, node => node.disabled), true);
  await press(words, 'I have read the changed request');
  await page.waitForSelector(`${line(words)} [type=submit]:not(:disabled)`);
  await press(words, 'Send');
  await gone(words);
  assert.equal(sent().at(-1).command.expected_request_revision, 2);
  assert.deepEqual(sent().at(-1).command.response, { kind: 'text', text: 'Sample title' });

  // Answered in the chat or in WhatsApp: the line closes through the live channel.
  state.ledgerItems = [];
  await changed();
  await gone(elsewhere);
  await page.waitForFunction(() => document.querySelector('[aria-labelledby="today-needs-you"]').textContent.includes('Nothing needs you'));
}

// A message that never started is stuck until the owner starts or drops it.
export async function startOrDrop({ page, state, origin, phone, screenshot }) {
  const waiting = (id, name, n, can_start, more = 0) => ({ conversation: { id, title: name }, message_id: `00000000-0000-4000-8000-${String(n).padStart(12, '0')}`,
    text: 'Send the sample list', since_ms: Date.now() - 90_000_000, can_start, can_drop: true, attempt: `withdrawn:synthetic-${n}`, more });
  const lost = waiting(A, 'Assistant', 871, true, 2), held = waiting(B, 'Research notes', 872, false);
  state.ledgerItems = [];
  Object.assign(state.taskCenter, { notStarted: [lost, held], stuck: [], running: [] });
  const line = row => `.ledger-today [data-message="${row.message_id}"]`;
  const press = (row, label) => page.$eval(line(row), (node, label) =>
    [...node.querySelectorAll('button')].find(button => button.textContent === label).click(), label);
  await page.reload({ waitUntil: 'domcontentloaded' });
  await page.waitForSelector(`${line(held)} button`, { visible: true });
  const labels = row => page.$$eval(`${line(row)} button`, nodes => nodes.map(node => node.textContent));
  assert.deepEqual([await labels(lost), await labels(held)], [['Start again', 'Drop'], ['Drop']]);
  assert.match(await page.$eval(line(lost), node => node.textContent), /never started: “Send the sample list”.*2 more/s);
  assert.equal(await page.$eval('.ledger-today', view => view.scrollWidth <= view.clientWidth + 1), true);
  if (phone) assert.ok(await page.$$eval('.ledger-today .ledger-actions button', nodes => nodes.every(node => node.getBoundingClientRect().height >= 40)));
  await screenshot('never-started');
  await press(lost, 'Start again');
  await page.waitForFunction(selector => !document.querySelector(selector), {}, line(lost));
  // Started again on another device meanwhile: a Drop of the old line does nothing.
  const seen = held.attempt;
  state.taskCenter.notStarted[0].attempt = 'queued:synthetic';
  await press(held, 'Drop');
  await page.waitForFunction(selector => document.querySelector(selector)?.textContent.includes('Not done.'), {}, line(held));
  state.taskCenter.notStarted[0].attempt = seen;
  await press(held, 'Drop');
  await page.waitForFunction(selector => !document.querySelector(selector), {}, line(held));
  assert.deepEqual(state.inputPosts.splice(0), [[lost.message_id, 'start'], [held.message_id, 'drop']]);
  await page.waitForFunction(() => document.querySelector('[aria-labelledby="today-stuck"]').textContent.includes('Nothing is stuck'));

  // Every active chat is in the list. One that is not says why.
  assert.equal(await page.$('#today-not-in-list'), null);
  state.taskCenter.notInList = [{ conversation: { id: C, title: 'Queued errands' }, opted_out: true }];
  await page.waitForFunction(() => document.querySelector('[aria-labelledby="today-not-in-list"]')?.textContent
    .includes('Queued errandsYou left it out in the settings of this chat'), { timeout: 10000 });
  state.taskCenter.notInList = [];
}

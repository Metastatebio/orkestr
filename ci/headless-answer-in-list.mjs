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

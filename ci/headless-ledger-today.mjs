import assert from 'node:assert/strict';
import { A, C } from './headless-workspace-mock.mjs';
import { uuid } from './headless-workspace-fixtures.mjs';
import { request } from './headless-needs-you.mjs';
import { answerInList, startOrDrop } from './headless-answer-in-list.mjs';
import { createLive, pushChanged } from './headless-live-channel-mock.mjs';

const COUNTERS = '/api/v2/task-center/counters';

export async function ledgerToday({ page, state, origin, phone, screenshot }) {
  const saved = { ledgerItems: state.ledgerItems, taskCenter: state.taskCenter, liveChannel: state.liveChannel };
  const question = request(41, A, 'Assistant', 'information', 'Which title should we use for the report?');
  const input = uuid(4201);
  const now = Date.now();
  const hour = 60 * 60 * 1000;
  const verifiedAt = now - 3 * hour;
  const outcome = 'The sample export passed validation.';
  const progress = (progress_kind, summary, occurred_ms) => ({
    subject: { kind: 'task', id: uuid(4202) }, progress_kind, summary, occurred_ms,
    evidence: { id: uuid(4203), recorded_by: 'owner', recorded_ms: occurred_ms,
      evidence: { kind: 'message', source_id: input, source_ms: occurred_ms,
        reason: 'Synthetic evidence', verification: { kind: 'verified', receipt: { kind: 'ledger_event', sequence: 39 } } } },
  });
  const thread = (id, title, fields = {}) => ({
    conversation: { id, title }, blockers: [], enrolled: true, goals: [], ...fields,
  });
  const old = 'The older report was filed.';
  const today = '.ledger-today';
  const needsYou = '[aria-labelledby="today-needs-you"]';
  const stuck = '[aria-labelledby="today-stuck"]';
  const waiting = '[aria-labelledby="today-waiting"]';
  const running = '[aria-labelledby="today-running"]';
  const changed = '[aria-labelledby="today-changed"]';
  const goto = route => page.goto(`${origin}/${route}`, { waitUntil: 'domcontentloaded' });
  const noOverflow = async () => {
    assert.ok(await page.$eval(today, view =>
      [document.documentElement, view.closest('.workspace-page'), view].every(el => el.scrollWidth <= el.clientWidth + 1)),
    `Today fits ${page.viewport().width} CSS pixels`);
  };
  const headings = () => page.$$eval(`${today} h3`, nodes => nodes.map(node => node.textContent));
  const sections = () => page.$$eval(`${today} > *`, nodes => nodes.map(node => node.tagName));
  const writes = state.ledgerPosts.length;
  const alerts = () => state.requests.filter(call => call === 'GET /api/v2/operator-alerts').length;
  const priorAlerts = alerts();
  try {
    state.ledgerItems = [question];
    state.liveChannel = createLive();
    const chat = (n, title, minutes, fields) => ({ conversation: { id: uuid(n), title }, since_ms: now - minutes * 60_000, ...fields });
    const work = { waiting_for_room: false, task: 'Check the sample list', next_step: 'Send the summary' };
    state.taskCenter = { goalPageSize: 2, rows: [], remaining: 2,
      stuck: [chat(4206, 'Broken export', 130, { kind: 'execution_failed', more: 2 })],
      // A chat with a question is not listed a second time as running.
      running: [{ ...chat(4207, 'Assistant', 5, work), conversation: { id: A, title: 'Assistant' } },
        chat(4208, 'Sample list', 5, work), chat(4209, 'Late start', 2, { waiting_for_room: true })],
      blocked: [
        chat(4210, 'Invoices', 60, { title: 'Pay on time', text: 'The bank form is missing', on: 'owner', checked_ms: now - 9 * 86_400_000 }),
        chat(4207, 'Assistant', 180, { title: 'Offer', text: 'No price yet', on: { person: 'Supplier' }, checked_ms: now }),
        { ...chat(4211, 'Old notes', 0, { title: 'Archive', text: 'Something was missing' }), since_ms: undefined }],
      threads: [
      thread(A, 'Assistant'),
      thread(uuid(4204), 'Quiet thread'),
      thread(uuid(4205), 'Older report', { last_verified_progress: progress('deliverable', old, now - 25 * hour) }),
      thread(C, 'Sample export', {
        last_verified_progress: progress('checkpoint', 'The routine check passed.', now - 5 * 60_000),
        outcome_before_checkpoint: { ...progress('deliverable', outcome, verifiedAt), message_sequence: 37 },
      }),
    ] };
    await goto('#ledger');
    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.waitForSelector(`${today} ${changed} li`);
    await page.waitForSelector(`${today} ${needsYou} li`);
    assert.equal(await page.$eval('.heading-title h2', node => node.textContent), 'Today');
    assert.deepEqual(await sections(), ['SECTION', 'SECTION', 'SECTION', 'SECTION', 'SECTION', 'A']);
    assert.deepEqual(await headings(), ['Needs you', 'Stuck', 'Waiting for others', 'Running', 'What changed']);
    const lines = group => page.$$eval(`${today} ${group} li`, rows =>
      rows.map(row => [...row.children].filter(part => !part.matches('form')).map(part => part.textContent)));
    const question1 = ['Assistant', await page.$eval(`${needsYou} time`, node => node.textContent),
      question.request.question, `Next: ${question.request.after_answer}`, 'Open in the chat'];
    const toChat = 'Open the chat';
    const needs = await lines(needsYou);
    // It names the owner, so it stays here however old the check is.
    assert.match(needs[1].splice(3, 1)[0], /^Not checked since ./);
    assert.deepEqual(needs, [question1, ['Invoices', '1 h', 'The bank form is missing · Pay on time',
      'Next: tell the chat; it asks you in its next session', toChat]]);
    const others = await lines(waiting);
    assert.match(others[0].splice(3, 1)[0], /^Checked ./);
    assert.deepEqual(others, [
      ['Assistant', '3 h', 'No price yet · Offer', 'Next: Supplier must act', toChat],
      ['Old notes', 'Something was missing · Archive', toChat]]);
    assert.equal(await page.$eval(`${waiting} details`, node => node.open), false);
    assert.match(await page.$eval(`${needsYou} > p`, node => node.textContent), /^2 more chats have a question for you/);
    assert.deepEqual(await lines(stuck), [['Broken export', '2 h', 'The last job did not finish · 2 more',
      'Next: open the chat and start it again if you still need it']]);
    assert.deepEqual(await lines(running), [
      ['Sample list', '5 min', 'Check the sample list', 'Next: Send the summary'],
      ['Late start', '2 min', 'Waiting for room', 'Next: starts by itself when another chat is done']]);
    assert.deepEqual(await page.$$eval(`${today} ${needsYou} li a`, links => links.map(link => link.getAttribute('href'))),
      [`#conversation/${A}`, `#conversation/${A}/request/${question.request.id}`,
        `#conversation/${uuid(4210)}`, `#conversation/${uuid(4210)}`]);
    const time = await page.$eval(`${today} ${changed} time`, node => node.textContent);
    assert.ok(time.trim());
    assert.deepEqual(await page.$$eval(`${today} ${changed} li`, rows => rows.map(row => row.textContent)),
      [`Sample export · ${outcome} · ${time}`]);
    assert.deepEqual(await page.$$eval(`${today} ${changed} li a`, links => links.map(link => link.getAttribute('href'))),
      [`#conversation/${C}`, `#conversation/${C}/history?input=${input}&at=37`]);
    assert.equal(await page.$(`${today} :is(input,select)`), null);
    assert.equal(await page.$eval('.today-inbox', link => link.textContent + link.getAttribute('href')), 'Inbox#ledger/alerts');
    assert.equal(await page.$eval('.global-needs-you .ledger-count', badge => badge.checkVisibility()), false);
    await noOverflow();
    await screenshot('populated');

    await page.waitForFunction(path => globalThis.orkestrLive?.current(path), {}, COUNTERS);
    const updated = state.taskCenter.threads.at(-1);
    const resolution = 'The missing sample arrived.';
    delete updated.outcome_before_checkpoint;
    updated.last_verified_progress = progress('blocker_resolution', resolution, Date.now());
    state.taskCenterSequence += 1;
    assert.ok(pushChanged(state, COUNTERS) > 0);
    await page.waitForFunction((selector, text) => document.querySelector(selector)?.textContent.includes(text),
      { timeout: 10000 }, changed, resolution);
    assert.equal(await page.$$eval(`${today} ${changed} li`, rows => rows.length), 1);

    // A group that cannot be read keeps its last reading and says from when it is.
    state.todayUnreadable = ['stuck'];
    state.taskCenter.stuck = [];
    await page.waitForFunction(selector => /could not be read\. Last read /.test(document.querySelector(selector).textContent),
      { timeout: 10000 }, stuck);
    assert.equal((await lines(stuck)).length, 1);
    assert.equal((await lines(running)).length, 2, 'the other groups stay current');
    await screenshot('unreadable');
    // The next good reading is shown without a reload.
    delete state.todayUnreadable;
    await page.waitForFunction(selector => document.querySelector(selector).textContent.includes('Nothing is stuck'),
      { timeout: 10000 }, stuck);
    assert.equal(alerts(), priorAlerts, 'System alerts only load when opened');
    assert.equal(state.ledgerPosts.length, writes, 'Today is read-only');

    state.ledgerItems = [];
    Object.assign(state.taskCenter, { threads: [], stuck: [], running: [], blocked: [] });
    await goto('#ledger');
    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.waitForSelector(`${today} ${needsYou} p`);
    assert.deepEqual(await sections(), ['SECTION', 'SECTION', 'SECTION', 'SECTION', 'A']);
    assert.deepEqual(await headings(), ['Needs you', 'Stuck', 'Waiting for others', 'Running']);
    assert.equal(await page.$eval(`${today} ${needsYou} p`, node => node.textContent), 'Nothing needs you');
    await noOverflow();
    await screenshot('empty');
    for (const bookmark of ['all', 'all?status=waiting', 'overview', 'threads', 'coverage', 'goals']) {
      await goto(`#ledger/${bookmark}`);
      await page.waitForSelector(`${today} ${needsYou} p`);
    }
    await answerInList({ page, state, origin, phone, screenshot });
    await startOrDrop({ page, state, origin, phone, screenshot });
  } finally {
    delete state.todayUnreadable;
    Object.assign(state, saved);
  }
}

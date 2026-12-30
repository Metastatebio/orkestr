import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { LIMITS, uuid } from './headless-workspace-fixtures.mjs';
import { installIntakeCapture } from './headless-receipt-capture.mjs';

function seedQuestion(home, thread, number, question, { blocking = true, quotable = false } = {}) {
  const db = new DatabaseSync(join(home, 'core.sqlite3'));
  const id = uuid(8000 + number);
  try {
    db.exec('PRAGMA busy_timeout=5000');
    // Seed a question without starting a provider run.
    const now = Date.now();
    const change = db.prepare(`INSERT INTO ledger_requests
      (id, owner_id, conversation_id, number, request_key, kind, question, after_answer,
       blocking, state, revision, delivery, created_ms, updated_ms)
      SELECT ?, owner_id, id, ?, ?, 'information', ?, 'Continue the synthetic task.',
             ?, 'open', 1, 'web_only', ?, ? FROM conversations WHERE id=?`)
      .run(id, number, `synthetic-question-${number}`, question, Number(blocking), now, now, thread);
    assert.equal(change.changes, 1);
    const source = quotable ? uuid(9000 + number) : undefined;
    if (source) {
      db.prepare(`INSERT INTO conversation_posts
        (id, owner_id, conversation_id, request_key, author, label, text, after_sequence, created_ms)
        SELECT ?, owner_id, id, ?, 'agent', 'Question', ?, 0, ? FROM conversations WHERE id=?`)
        .run(source, `synthetic-post-${number}`, question, now, thread);
      db.prepare(`INSERT INTO ledger_request_sources
        (request_id, owner_id, conversation_id, request_revision, source_kind, source_id, text_sha256, created_ms)
        SELECT id, owner_id, conversation_id, revision, 'post', ?, ?, ? FROM ledger_requests WHERE id=?`)
        .run(source, createHash('sha256').update(question).digest('hex'), now, id);
    }
    return { id, short_ref: `R-${number}`, source };
  } finally {
    db.close();
  }
}

// Core takes a chat into the list by itself, but only at its next pass.
function takePart(home, thread) {
  const db = new DatabaseSync(join(home, 'core.sqlite3'));
  try {
    db.exec('PRAGMA busy_timeout=5000');
    db.prepare(`INSERT OR IGNORE INTO ledger_enrollments(owner_id, conversation_id, enrolled_ms)
      SELECT owner_id, id, ? FROM conversations WHERE id=?`).run(Date.now(), thread);
  } finally {
    db.close();
  }
}

export async function needsYouAfterChat(browser, origin, home) {
  const page = await browser.newPage();
  try {
    await page.goto(origin, { waitUntil: 'domcontentloaded' });
    const api = async (path, method = 'GET', body, status = 200) => {
      const result = await page.evaluate(async (path, method, body) => {
        const headers = {};
        if (body !== undefined) {
          const session = await (await fetch('/api/v2/browser/session')).json();
          headers['content-type'] = 'application/json';
          headers['x-orkestr-csrf'] = session.csrf_token;
        }
        const response = await fetch(path, { method, headers, body: JSON.stringify(body) });
        return { status: response.status, value: await response.json() };
      }, path, method, body);
      assert.equal(result.status, status, `${method} ${path}`);
      return result.value;
    };
    const { global_conversation_id: thread } = await api('/api/v2/browser/session');
    const base = `/api/v2/conversations/${thread}`;
    takePart(home, thread);
    const { conversation_id: otherThread } = await api('/api/v2/projects', 'POST', {
      client_request_id: 'sample-unanswered', name: 'Another sample thread',
    }, 201);
    const explicit = seedQuestion(home, thread, 1, 'Which file format should we use?');
    const blocking = seedQuestion(home, thread, 2, 'Which file should we publish?');
    const elsewhere = seedQuestion(home, otherThread, 3, 'Which sample should we cite?');
    const answered = seedQuestion(home, thread, 4, 'What is the sample title?', {
      blocking: false, quotable: true,
    });
    const unrelated = seedQuestion(home, thread, 5, 'Which date goes on the report?', { blocking: false });
    await api('/api/v2/ledger/commands', 'POST', { command_id: 'answer-format', command: {
      kind: 'request.respond', request_id: explicit.id, expected_request_revision: 1,
      response: { kind: 'text', text: 'Plain text' },
    } }, 201);

    // Let the real bundle mount chat without configuring or invoking a provider.
    // Intake, history, Needs you and the ledger commands still use the real API.
    await page.setRequestInterception(true);
    page.on('request', request => {
      const url = new URL(request.url());
      if (url.pathname !== '/api/v2/beta') return request.continue();
      return request.respond({ status: 200, contentType: 'application/json', body: JSON.stringify({
        schema_version: 1, conversation_id: thread, provider: 'codex', role: 'deep',
        controls: { stop: false, steer: false, accept: false }, limits: LIMITS,
      }) });
    });
    await page.goto(`${origin}/#conversation/${thread}`, { waitUntil: 'domcontentloaded' });
    await page.reload({ waitUntil: 'domcontentloaded' });
    const card = request => `#needs-you-here [data-request="${request.short_ref}"]`;
    await page.waitForSelector(card(blocking), { visible: true });
    assert.equal(await page.$(card(explicit)), null, 'A recorded answer clears its card');
    const requests = '/api/v2/ledger/needs-you';
    const send = async text => {
      const admitted = page.waitForResponse(response => response.url() === `${origin}${base}/messages`
        && response.request().method() === 'POST');
      await page.type('#composer', text);
      await page.click('.message-composer button[type="submit"]');
      const receipt = await admitted;
      assert.equal(receipt.status(), 202);
      await page.waitForFunction(() => document.getElementById('composer')?.value === '');
      return JSON.parse(receipt.request().postData());
    };
    await send("What's the status?");
    const afterDiscussion = await api(requests);
    assert.deepEqual(afterDiscussion.items.map(({ request }) => request.id),
      [blocking.id, elsewhere.id, answered.id, unrelated.id]);

    // Quoting the source scopes the reply. Opt out to test visibility without
    // the binder recording a response.
    await api(`/api/v2/task-center/enrollment-policy?conversation=${thread}`, 'PUT', { conversation: thread, enrolled: false });
    const post = `[data-post-id="${answered.source}"]`;
    await page.waitForSelector(`${post} .message-menu-toggle`, { visible: true });
    await page.$eval(`${post} .message-menu-toggle`, button => button.click());
    await page.waitForSelector(`${post} .message-menu-item`);
    await page.$$eval(`${post} .message-menu-item`, items => items.find(button => button.textContent.trim() === 'Reply').click());
    await page.waitForSelector('.composer-quote', { visible: true });
    const reply = await send('Call it the sample report.');
    assert.equal(reply.reply_to.message_id, answered.source);

    const remaining = await api(requests);
    assert.deepEqual(remaining.items.map(({ request }) => request.id), [blocking.id, elsewhere.id, unrelated.id]);
    assert.equal(remaining.by_conversation[thread], 2);
    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.waitForSelector(card(blocking), { visible: true });
    const reloaded = await api(requests);
    assert.deepEqual(reloaded.items.map(({ request }) => request.id), [blocking.id, elsewhere.id, unrelated.id],
      'A quoted answer clears only its reminder after reload');

    await page.goto(`${origin}/#conversation/${thread}/request/${unrelated.id}`);
    const action = '.request-thread-context .ledger-clear-request';
    await page.waitForSelector(action, { visible: true });
    await page.evaluate(installIntakeCapture, '/api/v2/ledger/commands');
    await page.click(action);
    await page.waitForFunction(() => ['complete', 'failed'].includes(globalThis.__orkestrCIReceipt?.state));
    const captured = await page.evaluate(() => globalThis.__orkestrCIReceipt);
    assert.equal(captured.state, 'complete', 'Clear request receipt capture failed');
    assert.equal(captured.status, 201);
    const receipt = captured.body;
    assert.equal(receipt.request.state, 'cancelled');
    assert.equal(receipt.response, undefined);
    assert.equal(receipt.continuation, undefined);
    console.log('PASS: Needs you clears recorded and scoped chat answers, keeps blocking and unrelated questions, and clears optional requests on demand');

    // The setup and login in headless-rendering supply the real path-scoped cookie.
    await page.click('.global-settings');
    const link = 'a[href="/api/v2/whatsapp-device-link"]';
    await page.waitForSelector(link, { visible: true });
    const script = page.waitForResponse(response => response.url() === `${origin}/api/v2/whatsapp-device-link/page.js`);
    const [opened] = await Promise.all([page.waitForNavigation(), page.click(link)]);
    assert.equal(opened.status(), 200);
    assert.equal((await script).status(), 200);
    assert.equal(await page.$eval('h1', heading => heading.textContent), 'WhatsApp device link');
  } finally {
    await page.close();
  }
}

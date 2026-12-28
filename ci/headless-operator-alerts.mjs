import assert from 'node:assert/strict';
import { A, B } from './headless-workspace-mock.mjs';
import { createLive, pushChanged } from './headless-live-channel-mock.mjs';

const PATH = '/api/v2/operator-alerts';
const title = '<img src=x onerror="globalThis.syntheticAlertExecuted=true">';

export async function operatorAlerts({ page, state, origin, phone }) {
  const priorChannel = state.liveChannel;
  const priorAlerts = state.operatorAlerts;
  const priorItems = state.ledgerItems;
  const priorEntries = state.sidebarEntries;
  // A response awaiting validation remains unresolved in the request list.
  state.ledgerItems = priorItems.map(item => item.request.short_ref === 'R-2'
    ? { ...item, request: { ...item.request, state: 'response_received' } } : item);
  const reads = () => state.requests.filter(request => request === `GET ${PATH}`).length;
  state.liveChannel = createLive();
  await page.evaluateOnNewDocument(() => {
    globalThis.orkestrLiveTuning = { backoffScale: 0.01, helloMs: 300, sseSyncMs: 30 };
  });
  const badge = count => page.waitForFunction(n => document.querySelector('.global-needs-you .ledger-count')?.textContent === String(n), {}, count);
  const tab = '.today-inbox[href="#ledger/alerts"]';
  const openAlerts = async () => {
    await page.waitForSelector(tab, { visible: true });
    await page.focus(tab);
    await page.keyboard.press('Enter');
    await page.waitForSelector('.operator-alerts');
    assert.equal(await page.evaluate(() => location.hash), '#ledger/alerts');
  };
  const chatCounts = () => page.$$eval('.chat-needs-you', nodes => nodes.map(node => node.textContent).sort());
  const watch = () => page.waitForFunction(path => globalThis.orkestrLive?.current(path), { timeout: 10000 }, PATH);
  const publish = snapshot => {
    state.operatorAlerts = snapshot;
    pushChanged(state, PATH);
  };
  try {
    const closedReads = reads();
    await page.goto(`${origin}/#conversation/${A}`, { waitUntil: 'domcontentloaded' });
    await page.reload({ waitUntil: 'domcontentloaded' });
    await badge(1);
    assert.equal(reads(), closedReads, 'closed system details do not poll alerts');
    await page.waitForSelector('.chat-needs-you');
    const priorChatCounts = await chatCounts();
    await page.click('.global-needs-you');
    await page.waitForFunction(() => location.hash === '#ledger');
    await page.waitForSelector('.ledger-today .today-answer');
    assert.equal(await page.evaluate(() => location.hash), '#ledger');
    assert.equal(await page.$('.task-center-views, .task-center-counters'), null);
    assert.equal(reads(), closedReads, 'catch-up itself does not read operator diagnostics');
    assert.equal(await page.$('.operator-alerts'), null);
    await openAlerts();
    await page.waitForFunction(() =>
      document.querySelector('.operator-alerts .ledger-status')?.textContent === 'Nothing open.');
    assert.equal(await page.$('.operator-alerts .operator-alert'), null, 'the empty snapshot has no cards');
    assert.ok(reads() > 0, 'the empty snapshot came from the HTTP fixture');

    const now = Date.now();
    const row = (name, source, severity, lastSeen, actionItem, state = 'firing') => ({
      id: name, name, source, severity, action_item: actionItem, state, title,
      case_id: '#C-1', what: 'Synthetic alert detail', link: 'https://example.invalid/alert',
      count: 3, first_seen: now - 600_000, opened: lastSeen, last_seen: lastSeen,
      resolved_at: state === 'resolved' ? lastSeen : null, updated_ms: lastSeen,
    });
    const first = row('newest', 'synthetic:dev', 'warn', now, true);
    const resolved = row('cleared', 'sample', 'ok', now, false, 'resolved');
    const info = { ...row('notice', 'other', 'info', now - 1000, false), link: 'http://example.invalid/alert' };
    const nonAction = row('older', 'synthetic:dev', 'warn', now - 2000, false);
    await page.click('.ledger-page > a[href="#ledger"]');
    await page.waitForSelector('.ledger-today .today-answer');
    publish({
      alerts: [first, info, nonAction, resolved], totals: { firing_action: 4, firing: 6, resolved: 1 }, truncated: true,
    });
    await badge(1);
    await page.waitForFunction(() => document.querySelectorAll('.ledger-today .today-row').length === 2, { timeout: 10000 });
    assert.equal(await page.$$eval('.ledger-today .today-answer', links => links.length), 1);
    assert.equal(await page.$$eval('.ledger-today .today-row > a[href="#ledger/alerts"]', links => links.length), 1,
      'only the alert that needs an action is in the list');
    await openAlerts();
    assert.equal(await page.$('.today-row'), null, 'the Inbox has no duplicate thread questions');
    await page.waitForSelector('.operator-alerts .operator-alert', { visible: true });
    const heading = '.operator-alerts h2';
    assert.equal(await page.$eval(heading, node => node.textContent), 'Inbox Posteingang');
    assert.deepEqual(await page.$$eval('.operator-alert-totals li', nodes => nodes.map(node => node.textContent)),
      ['6 open', '1 closed']);
    await badge(1);
    assert.equal(await page.$('.task-center-counters'), null);
    // New entries come first, newest first. "Seen up to here" moves the mark
    // over that entry and everything older; the rest stays new.
    const names = selector => page.$$eval(`${selector} .operator-alert-name`, nodes => nodes.map(node => node.textContent));
    assert.equal(await page.$eval('#inbox-new-title', node => node.textContent), 'New (3)');
    assert.deepEqual(await names('.inbox-new'), ['newest', 'notice', 'older']);
    assert.equal(await page.$('.inbox-new ~ .operator-alert-group'), null);
    await page.$eval('.inbox-new li:nth-of-type(2) .inbox-seen', node => node.click());
    await page.waitForFunction(() => document.querySelector('#inbox-new-title')?.textContent === 'New (1)');
    assert.deepEqual(await names('.inbox-new'), ['newest']);
    await page.click('.inbox-all-seen');
    await page.waitForFunction(() => !document.querySelector('.inbox-new'));
    assert.deepEqual(state.alertsSeen.slice(-2), [info.opened, first.opened]);
    assert.deepEqual(await page.$$eval('.operator-alert-group h3', nodes => nodes.slice(0, 2).map(node => node.textContent)),
      ['synthetic:dev', 'other']);
    assert.deepEqual(await page.$$eval('.operator-alert-group:first-of-type .operator-alert-name', nodes => nodes.slice(0, 2).map(node => node.textContent)),
      ['newest', 'older']);
    assert.equal(await page.$eval('.operator-alert h4', node => node.textContent), title);
    assert.equal(await page.$('.operator-alerts img'), null);
    assert.equal(await page.evaluate(() => globalThis.syntheticAlertExecuted), undefined);
    assert.equal(await page.$eval('.operator-alert a', node => node.href), 'https://example.invalid/alert');
    assert.equal(await page.$eval('.operator-alert a', node => node.relList.contains('noopener')), true);
    assert.equal(await page.$eval('.operator-alert-badge[data-severity="info"]',
      node => node.closest('.operator-alert').querySelector('a') === null), true, 'HTTP links are omitted');
    assert.match(await page.$eval('.operator-alert-meta', node => node.textContent), /newest.*× 3.*Since .* · last /);
    assert.equal(await page.$eval('.operator-alert-meta', node => getComputedStyle(node).display),
      'flex', 'the Alerts stylesheet is applied to alert metadata');
    assert.deepEqual(await chatCounts(), priorChatCounts);
    const summary = '.operator-alerts-resolved summary';
    assert.equal(await page.$eval(summary, node => node.textContent), 'Closed (1)');
    assert.equal(await page.$('.operator-alerts-resolved[open]'), null);
    await page.focus(summary);
    await page.keyboard.press('Enter');
    await page.waitForSelector('.operator-alerts-resolved[open] h4', { visible: true });

    // Service levels: read once when opened. A failed measurement says so.
    const openLevels = async () => {
      await page.waitForFunction(() => [...document.querySelectorAll('.operator-alerts-resolved > summary')].at(-1)?.textContent === 'Service levels');
      await page.evaluate(() => [...document.querySelectorAll('.operator-alerts-resolved > summary')].at(-1).click());
    };
    await openLevels();
    await page.waitForFunction(() => document.querySelector('.operator-alerts').textContent.includes('Unknown. The service levels could not be read.'));
    const level = (name, value, limit, percent) => ({ name, title: name, value, limit, percent });
    state.serviceLevels = { read_ms: now, counts: [], levels: [
      level('Answers', 98.97, 99, true), level('Open', 0, 0, false), level('Mail', null, 95, true)] };
    await page.reload({ waitUntil: 'domcontentloaded' });
    await openLevels();
    await page.waitForSelector('.service-levels li', { visible: true });
    assert.deepEqual(await page.$$eval('.service-levels li', nodes => nodes.map(node => node.textContent)),
      ['Answers · missed: 98.9 %, at least 99 %', 'Open · met: 0, at most 0', 'Mail · nothing to measure yet']);
    if (process.env.SCREENSHOT_DIR) await page.screenshot({ path: `${process.env.SCREENSHOT_DIR}/levels-${phone ? 'phone' : 'desktop'}.png`, fullPage: true });

    // Send to chat fills that chat's message box and sends nothing. The list is
    // the sidebar's own: opening it reads nothing.
    const sidebarReads = () => state.requests.filter(request => request.startsWith('GET /api/v2/sidebar')).length;
    const priorSidebar = sidebarReads();
    const posts = () => state.requests.filter(request => request.startsWith('POST ')).length;
    const priorPosts = posts();
    await page.$eval('.operator-alert-group .inbox-send', node => node.click());
    await page.waitForSelector('.inbox-chats li button', { visible: true });
    assert.equal(sidebarReads(), priorSidebar);
    assert.match(await page.$eval('.inbox-chats .inbox-chat-detail', node => node.textContent), /\S/);
    if (process.env.SCREENSHOT_DIR) await page.screenshot({ path: `${process.env.SCREENSHOT_DIR}/inbox-${phone ? 'phone' : 'desktop'}.png` });
    await page.type('.inbox-chats input', 'research');
    await page.waitForFunction(() => document.querySelectorAll('.inbox-chats li').length === 1);
    if (phone) assert.ok(await page.$eval('.operator-alerts', node => node.scrollWidth - node.clientWidth) <= 1, 'the chat list fits');
    await page.$eval('.inbox-chats li button', node => node.click());
    await page.waitForFunction(() => document.querySelector('#composer')?.value.startsWith('From my Orkestr inbox: '));
    assert.match(await page.$eval('#composer', node => node.value), /Source: synthetic:dev \/ newest \(warn, seen 3 times\)[^]*https:\/\/example\.invalid\/alert$/);
    assert.equal(posts(), priorPosts, 'nothing is sent');
    await page.$eval('#composer', node => { node.value = ''; node.dispatchEvent(new Event('input', { bubbles: true })); });
    await page.evaluate(() => { location.hash = '#ledger/alerts'; });
    await page.waitForSelector('.operator-alert-group .operator-alert');

    // Two chats whose names the browser shows alike: the ids tell them apart,
    // and the text goes to the one that was picked.
    state.sidebarEntries = (entry, at) => [entry(`v2:${A}`, 'Ops East', at - 1000), entry(`v2:${B}`, 'Ops  East', at - 1000)];
    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.waitForSelector('.operator-alert-group .inbox-send');
    await page.$eval('.operator-alert-group .inbox-send', node => node.click());
    await page.waitForFunction(() => document.querySelectorAll('.inbox-chats li').length === 2);
    const rows = await page.$$eval('.inbox-chats li button', nodes => nodes.map(node =>
      [node.querySelector('.inbox-chat-name').innerText, node.querySelector('.inbox-chat-detail').innerText]));
    assert.deepEqual(rows.map(([name]) => name), ['Ops East', 'Ops East'], 'both look the same');
    for (const [index, id] of [A, B].entries()) assert.ok([id, id.slice(0, 8)].includes(rows[index][1].split('id ').at(-1)), rows[index][1]);
    assert.notEqual(rows[0][1], rows[1][1]);
    await page.$eval('.inbox-chats li:nth-of-type(2) button', node => node.click());
    await page.waitForFunction(id => location.hash.includes(id) &&
      document.querySelector('#composer')?.value.startsWith('From my Orkestr inbox: '), {}, B);
    assert.equal(posts(), priorPosts, 'nothing is sent');
    await page.$eval('#composer', node => { node.value = ''; node.dispatchEvent(new Event('input', { bubbles: true })); });
    state.sidebarEntries = priorEntries;
    await page.evaluate(() => { location.hash = '#ledger/alerts'; });
    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.waitForSelector('.operator-alert-group .operator-alert');

    // Mails and GitHub items have a view of their own: text and one link.
    const mail = { ...row('mail-1', 'inbox:Mail', 'info', now + 5000, false), case_id: null,
      what: 'Stranger <stranger@example.invalid>', link: 'https://example.invalid/mail' };
    publish({ alerts: [first, info, nonAction, resolved, mail], totals: { firing_action: 1, firing: 3, resolved: 1 }, truncated: false, seen: now });
    await page.waitForFunction(() => document.querySelector('.operator-alert-totals li')?.textContent === '3 open');
    assert.ok(!(await names('.operator-alerts')).includes('mail-1'), 'alerts stay among themselves');
    assert.equal(await page.$('.inbox-new'), null, 'a mail is not a new alert');
    await page.click('.inbox-views button:nth-of-type(2)');
    await page.waitForSelector('.copied-item');
    assert.deepEqual(await page.$$eval('.operator-alerts .operator-alert', nodes => nodes.map(node =>
      [node.querySelector('h4').textContent, node.querySelector('.operator-alert-meta span').textContent, node.querySelector('a').href, node.querySelectorAll('button, img').length])),
    [[title, 'Stranger <stranger@example.invalid>', 'https://example.invalid/mail', 0]]);
    assert.equal(await page.evaluate(() => globalThis.syntheticAlertExecuted), undefined);
    if (phone) assert.ok(await page.$eval('.operator-alerts', node => node.scrollWidth - node.clientWidth) <= 1, 'the mail view fits');
    await page.click('.inbox-views button:nth-of-type(1)');
    await page.waitForFunction(() => !document.querySelector('.copied-item'));

    if (phone) {
      const viewport = page.viewport();
      for (const width of [390, 320]) {
        // Changing touch or mobile emulation reloads the document in Puppeteer.
        await page.setViewport({ ...viewport, width, height: 430 });
        await page.waitForFunction(w => innerWidth === w && location.hash === '#ledger/alerts' &&
          document.querySelector('.operator-alerts .operator-alert'), {}, width);
        const { scroll, client } = await page.$eval('.operator-alerts',
          node => ({ scroll: node.scrollWidth, client: node.clientWidth }));
        assert.ok(scroll <= client + 1, `alerts fit ${width} CSS pixels (content ${scroll}, box ${client})`);
      }
      await page.setViewport({ ...viewport, width: 640, height: 800 });
      await page.evaluate(() => { document.documentElement.style.zoom = '2'; });
      const overflow = await page.$eval('.operator-alerts', node => node.scrollWidth - node.clientWidth);
      assert.ok(overflow <= 1, `alerts fit at 200% zoom (overflow ${overflow})`);
      await page.evaluate(() => { document.documentElement.style.zoom = ''; });
      await page.setViewport(viewport);
    }
    await watch();
    await new Promise(resolve => setTimeout(resolve, 750));
    const quiet = reads();
    await new Promise(resolve => setTimeout(resolve, 5250));
    assert.equal(reads(), quiet, 'quiet alerts never use a five-second poll');
    publish({
      alerts: [info, nonAction, resolved, { ...first, state: 'resolved', severity: 'ok', action_item: false, resolved_at: now }],
      totals: { firing_action: 0, firing: 2, resolved: 2 }, truncated: false,
    });
    await badge(1);
    await page.waitForFunction(() => document.querySelector('.operator-alerts-resolved summary')?.textContent === 'Closed (2)');
  } finally {
    state.liveChannel = priorChannel;
    state.operatorAlerts = priorAlerts;
    delete state.serviceLevels;
    state.ledgerItems = priorItems;
    state.sidebarEntries = priorEntries;
  }
}

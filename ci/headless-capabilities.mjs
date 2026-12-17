// ORK-921 W1-03: the Files panel's Capabilities list in the real WASM bundle
// against the synthetic scoped view (headless-capabilities-mock.mjs). Two
// chats get distinct lists; a chat with no grant sees no entry at all. Every
// seeded entry shows kind, version, lifecycle, owner, grant, health and last
// run; a failing one links its alert case; no other chat's data appears.
import assert from 'node:assert/strict';
import { capabilityViews } from './headless-capabilities-mock.mjs';

const A = '00000000-0000-4000-8000-00000000000a';
const B = '00000000-0000-4000-8000-00000000000b';

const openChat = async (page, openDrawer, choose, label, name) => {
  await openDrawer(label);
  await choose(name);
  await page.waitForFunction(n => document.querySelector('.heading-title h2')?.textContent === n, { timeout: 15000 }, name);
};
const rows = page => page.$$eval('#chat-capabilities .capability-row', nodes => nodes.map(row => ({
  id: row.dataset.capability,
  version: row.querySelector('.capability-version')?.textContent,
  kind: row.querySelector('.capability-kind')?.textContent,
  lifecycle: row.querySelector('.capability-lifecycle')?.textContent,
  health: row.querySelector('.capability-health')?.textContent,
  lastRun: row.querySelector('.capability-last-run')?.textContent,
  owner: row.querySelector('.capability-owner')?.textContent,
  grant: row.querySelector('.capability-grant')?.textContent,
  alert: row.querySelector('.capability-alert a')?.textContent ?? null,
})));

export async function capabilitiesPage({ page, state, label, openDrawer, choose, screenshot, noHorizontalScroll }) {
  state.capabilityViews = capabilityViews();
  // Chat A: all four seeded capabilities with every field.
  await openChat(page, openDrawer, choose, label, 'Assistant');
  await page.click('#conversation-tab-files');
  await page.waitForSelector('#chat-capabilities .capability-row', { timeout: 20000 });
  const first = await rows(page);
  assert.deepEqual(first.map(r => [r.id, r.version, r.kind, r.lifecycle, r.health, r.lastRun]), [
    ['example.guide', '1.0.0', 'Skill', 'Active', 'No health check', 'Never run'],
    ['example.watcher', '1.2.0', 'Watcher', 'Active', 'Failing', 'Ran 15 min ago'],
    ['example.hook', '1.0.0', 'Hook', 'Active', 'Healthy', 'Ran 2 min ago'],
    ['example.host_tool', '2.0.0', 'Host tool', 'Disabled', 'Healthy', 'Ran 5 min ago'],
  ]);
  for (const row of first) {
    assert.equal(row.owner, 'Owner thread:sample-maintainer');
    assert.equal(row.grant, 'Granted to this chat');
  }
  assert.deepEqual(first.map(r => r.alert), [null, 'alert case #C-901', null, null], 'only the failing one links its case');
  assert.equal(await page.$eval('#chat-capabilities a[data-case]', a => a.getAttribute('href')), '#ledger/alerts');
  assert.equal(await page.$eval('.capability-row[data-capability="example.watcher"]', n => n.dataset.health), 'attention');
  await noHorizontalScroll();
  await screenshot(label, 'capabilities');
  // Chat B: a different principal, a different list; nothing of chat A.
  await openChat(page, openDrawer, choose, label, 'Research notes');
  await page.click('#conversation-tab-files');
  await page.waitForFunction(() => document.querySelector('#chat-capabilities .capability-row')?.dataset.capability === 'example.only_b', { timeout: 20000 });
  const second = await rows(page);
  assert.deepEqual(second.map(r => r.id), ['example.only_b']);
  const text = await page.$eval('#chat-capabilities', n => n.innerText);
  for (const hidden of ['example.guide', 'example.watcher', 'example.hook', 'example.host_tool', '#C-901', A, B]) {
    assert.ok(!text.includes(hidden), `chat B sees nothing of ${hidden}`);
  }
  // A chat without a grant sees no entry in the panel.
  await openChat(page, openDrawer, choose, label, 'Queued errands');
  await page.click('#conversation-tab-files');
  await page.waitForFunction(() => document.querySelector('#chat-capabilities')?.textContent.includes('No capabilities are granted to this chat.'), { timeout: 20000 });
  assert.equal(await page.$('#chat-capabilities .capability-row'), null, 'zero restricted entries');
  assert.ok(state.capabilityReads >= 3);
}

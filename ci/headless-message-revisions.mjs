// Messages that were edited or removed earlier: the chat shows the result, and
// no message offers to change it.
import assert from 'node:assert/strict';

const EDITED = '00000000-0000-4000-8000-000000009101';
const REMOVED = '00000000-0000-4000-8000-000000009102';
const OTHER = '00000000-0000-4000-8000-000000009103';
const NOTICES = ['00000000-0000-4000-8000-000000009104', '00000000-0000-4000-8000-000000009105'];
const PLAIN = '00000000-0000-4000-8000-000000009106';

const article = id => `article[data-message-id="${id}"]`;
const row = (page, id) => page.$eval(article(id), node => ({
  text: node.querySelector('.rich-text')?.textContent.trim() ?? '',
  edited: node.querySelector('.message-edited')?.textContent.trim() ?? '',
  removed: Boolean(node.querySelector('.message-removed')),
  menu: Boolean(node.querySelector('.message-menu')),
}));
const menu = async (page, id) => {
  await page.$eval(`${article(id)} .message-menu-toggle`, button => button.click());
  await page.waitForSelector(`${article(id)} .message-menu-list`);
  return page.$$eval(`${article(id)} .message-menu-item`, items => items.map(item => item.textContent.trim()));
};
// Focus moves into an open menu; Escape closes it and returns focus.
const escape = async (page, id) => {
  const focusIn = selector => page.waitForFunction((id, selector) => document.activeElement?.matches(selector)
    && document.activeElement.closest('article')?.dataset.messageId === id, {}, id, selector);
  await focusIn('.message-menu-list .message-menu-item');
  await page.keyboard.press('Escape');
  await page.waitForFunction(selector => !document.querySelector(selector), {}, `${article(id)} .message-menu-list`);
  await focusIn('.message-menu-toggle');
};

export async function messageRevisions({ page, state, origin, conversation, returnConversation, screenshot, label }) {
  const messages = state.messages[conversation];
  const edit = { revision: 1, kind: 'edit', text: 'Synthetic text, corrected', source: 'web', revised_at_ms: 1 };
  const removal = { revision: 1, kind: 'delete', source: 'web', revised_at_ms: 1 };
  const notice = (message_id, sequence, target_message_id, change) => ({ message_id, sequence, actor_kind: 'owner', origin: 'revision',
    text: '[Message corrected] synthetic notice', revisions: { notice_for: { target_message_id, change, agent_notified: true, agent_saw_earlier_text: true } } });
  state.messages[conversation] = [
    { message_id: EDITED, sequence: 1, actor_kind: 'owner', text: 'Synthetic text with a typo', revisions: { latest: edit } },
    { message_id: REMOVED, sequence: 2, actor_kind: 'owner', text: 'Synthetic removed text', revisions: { latest: removal } },
    { message_id: OTHER, sequence: 3, actor_kind: 'member',
      text: `[Replying to your message: "Synthetic removed text"] [quoted message id: ${REMOVED}]\n\nSynthetic member message`,
      reply_to: { message_id: REMOVED, author: 'owner', text: 'Synthetic removed text' } },
    notice(NOTICES[0], 4, EDITED, edit),
    notice(NOTICES[1], 5, REMOVED, removal),
    { message_id: PLAIN, sequence: 6, actor_kind: 'owner', text: 'Synthetic unchanged message' },
  ];
  try {
    await page.goto(`${origin}/#conversation/${conversation}`, { waitUntil: 'domcontentloaded' });
    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.waitForSelector(article(PLAIN), { timeout: 20000 });
    assert.deepEqual(await row(page, EDITED), { text: 'Synthetic text, corrected', edited: 'Edited', removed: false, menu: true });
    assert.deepEqual(await row(page, REMOVED), { text: '', edited: '', removed: true, menu: false }, 'a removed message shows no text and no menu');
    const notices = await page.$$eval('.revision-notice', nodes => nodes.map(node => node.textContent.trim()));
    assert.equal(notices.length, 2);
    assert.match(notices[0], /^You edited a message\./);
    assert.match(notices[1], /^You deleted a message\./);
    const quote = `${article(OTHER)} .transcript-quote`;
    assert.equal(await page.$eval(quote, block => block.textContent.trim()), 'Message not available');
    assert.equal(await page.$(`${quote} .quote-jump`), null, 'the removed text has no jump target');
    for (const id of [EDITED, OTHER, PLAIN]) {
      assert.deepEqual(await menu(page, id), ['Reply', 'Copy text'], 'a sent message cannot be changed');
      if (id === PLAIN) await screenshot(label, 'message-menu');
      await escape(page, id);
    }
    await screenshot(label, 'messages-edited-and-removed');
  } finally {
    state.messages[conversation] = messages;
    await page.goto(`${origin}/#conversation/${returnConversation}`, { waitUntil: 'domcontentloaded' });
    await page.reload({ waitUntil: 'domcontentloaded' });
  }
}

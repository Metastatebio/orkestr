// Exercise the real chat renderer; suppression must leave retained API data intact.
import assert from 'node:assert/strict';

export async function silentReplies({ page, state, origin, conversation, returnConversation, screenshot, label }) {
  const messages = state.messages[conversation];
  state.silentReplies = true;
  state.messages[conversation] = [...messages, {
    message_id: '00000000-0000-4000-8000-000000009029', sequence: 29, actor_kind: 'owner', text: 'NO_REPLY',
  }];
  try {
    await page.goto(`${origin}/#conversation/${conversation}`, { waitUntil: 'domcontentloaded' });
    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.waitForFunction(() => {
      const replies = [...document.querySelectorAll('.chat-messages .accepted-output')];
      return replies.length === 27 && replies.some(n => n.textContent.trim() === 'Why does NO_REPLY appear?')
        && [...document.querySelectorAll('.post-message .rich-text')].some(n => n.textContent.trim() === 'Synthetic post after a suppressed reply');
    }, { timeout: 20000 });
    const native = await page.evaluate(() => ({
      replies: [...document.querySelectorAll('.chat-messages .assistant-message .accepted-output')].map(n => n.textContent.trim()),
      bubbles: document.querySelectorAll('.chat-messages > .assistant-message:not(.post-message)').length,
      owner: [...document.querySelectorAll('.chat-messages .user-message .rich-text')].some(n => n.textContent.trim() === 'NO_REPLY'),
    }));
    assert.equal(native.owner, true, 'owner-authored marker remains visible');
    assert.equal(native.bubbles, 27, 'suppression leaves no empty assistant bubble');
    assert.equal(native.replies.includes('NO_REPLY'), true, 'quoted marker remains visible');
    assert.equal(native.replies.at(-1), 'Why does NO_REPLY appear?');
    const retained = await page.evaluate(async id => {
      const rows = await fetch(`/api/v2/conversations/${id}/accepted-results?after_sequence=25&limit=20`).then(r => r.json());
      const silent = rows.results.find(r => r.acceptance_sequence === 26);
      const payload = await fetch(`/api/v2/conversations/${id}/payloads/${silent.payload_id}`).then(r => r.json());
      return { rows: rows.results.length, removed: silent.payload_removed, text: payload.text };
    }, conversation);
    assert.deepEqual(retained, { rows: 3, removed: false, text: '  NO_REPLY\n' }, 'audit payload and acceptance are retained');
    await screenshot(label, 'silent-native-reply');

    assert.equal(state.requests.some(r => r.startsWith('DELETE ') && r.includes('/payloads/')), false);
  } finally {
    state.silentReplies = false;
    state.messages[conversation] = messages;
    await page.goto(`${origin}/#conversation/${returnConversation}`, { waitUntil: 'domcontentloaded' });
    await page.reload({ waitUntil: 'domcontentloaded' });
  }
}

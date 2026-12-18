import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import os from 'node:os';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const [legacyRoot] = process.argv.slice(2);
assert(legacyRoot, 'Pass the root of the pinned Legacy connectors checkout or release.');
const source = name => pathToFileURL(resolve(legacyRoot, 'packages/connectors/src', name));
const formatter = await import(source('whatsapp-formatting.js'));
const { scopedGroupReplyChunks, scopedReplyDeliveryType } =
  await import(source('whatsapp-scoped-group-formatting.js'));
const { operatorNoticeText } = await import(source('whatsapp-scoped-operator-footer.js'));
const { isSilentNoReply } = await import(source('scoped-group-message-pages.js'));
const fixture = JSON.parse(await readFile(new URL('rendering-baseline.json', import.meta.url), 'utf8'));

// Pin telemetry so expected UTF-8 includes real wording and separators.
Date.now = () => Date.parse(fixture.now);
os.loadavg = () => [0.25, 0, 0];
os.cpus = () => [{}];
process.cpuUsage = () => ({ user: 0, system: 0 });

const groups = [
  { chatId: 'owner-fixture@g.us' },
  { chatId: 'shared-fixture@g.us', whatsappNonOwnerMembers: true },
  { chatId: 'quiet-fixture@g.us', suppressWhatsAppDebugFooter: true },
];
const groupConfig = { groups, appendDebugFooter: true, ownerUserId: 'admin' };
const reply = {
  id: 'output-fixture',
  role: 'assistant',
  remoteMessageId: 'remote-fixture',
  remoteProvider: 'codex',
  remoteModel: 'fixture-model',
  remoteObservedReasoningEffort: 'high',
  parentMessageId: 'input-fixture',
};
const queued = { id: 'queued-fixture', role: 'user', state: 'queued' };
const inputs = {
  owner: { id: 'input-fixture', role: 'user', originOwner: true },
  participant: { id: 'input-fixture', role: 'user', originOwner: false },
};
function bytes(actual, expected, label) {
  assert.deepEqual(Buffer.from(actual), Buffer.from(expected), label);
}

for (const row of fixture.group) {
  const binding = groups[row.group];
  const message = { ...reply, chatId: binding.chatId };
  const thread = {
    id: 'thread-fixture',
    ownerUserId: row.isolated ? 'fixture-tenant' : groupConfig.ownerUserId,
    binding,
    whatsAppDebugProviderQuota: fixture.quota,
  };
  if (row.work_notice) {
    delete message.remoteProvider;
    delete message.remoteModel;
    delete message.remoteObservedReasoningEffort;
  }
  if (row.system_notice) message.remoteLayer = 'notice';
  let parent = inputs[row.author];
  if (row.coordinator_post) {
    Object.assign(message, {
      remoteLayer: 'coordinator',
      remoteIdentitySource: row.coordinator_post.verified ? 'post' : 'run',
      remoteThreadId: 'thread-fixture',
      remoteBackend: 'v2',
    });
    delete message.remoteProvider;
    delete message.remoteModel;
    delete message.remoteObservedReasoningEffort;
    parent = {
      ...parent, source: 'orkestr-v2-timer', timerId: 'post', postAuthor: 'coordinator',
      remoteThreadId: message.remoteThreadId, remoteBackend: message.remoteBackend,
      text: row.coordinator_post.label,
    };
  }
  const timer = row.work_notice ? { timerId: 'work-status' }
    : row.system_notice ? { timerId: 'post', postAuthor: 'operator' }
      : row.coordinator_post ? parent : null;
  const deliveryType = timer ? scopedReplyDeliveryType(timer) : 'final';
  const text = fixture.adapter[row.input];
  const chunks = scopedGroupReplyChunks({
    text, message, thread, messages: [parent, queued],
    config: groupConfig, formatter, env: {}, deliveryType,
  });
  assert.equal(chunks.length, 1, row.name);
  bytes(chunks[0], row.text, row.name);
}

for (const row of fixture.operator) {
  const to = groups[row.group]?.chatId ?? 'direct-fixture@c.us';
  const text = await operatorNoticeText({
    text: row.stacked ? fixture.operator_stacked : fixture.operator_body,
    to, config: groupConfig, formatter, fetchQuota: async () => ({ quota: fixture.quota }), env: {},
  });
  bytes(text, row.text, row.name);
}

for (const row of fixture.no_reply) {
  assert.equal(isSilentNoReply({ text: row.input }), row.legacy_relay_raw_silent, row.name);
  if (row.legacy_api.outcome === 'deliver') {
    assert.equal(isSilentNoReply({ text: row.legacy_api.text }), row.legacy_relay_export_silent, row.name);
  }
  if (row.render.outcome === 'silent') {
    assert.equal(isSilentNoReply({ visibility: 'silent', silentReason: row.render.receipt.reason }), true, row.name);
  } else {
    assert.equal(isSilentNoReply({ text: row.render.text }), false, row.name);
  }
}

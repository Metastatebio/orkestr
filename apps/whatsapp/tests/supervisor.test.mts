import assert from 'node:assert/strict';
import { setTimeout as delay } from 'node:timers/promises';
import { test } from 'node:test';
import type { SessionState } from '../../../checks/tests/contracts/whatsapp/v1/bindings.mjs';
import { BACKOFF_MS, FAILURE_DETAIL_LIMIT, failureDetail, supervise, type SupervisedSession } from '../src/supervisor.mjs';

// Each fake session ends after `lifetimeMs` unless a plan entry says otherwise.
function sessions(plan: { lifetimeMs?: number; state?: SessionState; closeMs?: number; fail?: Error }[]) {
  const record = { opened: 0, open: 0, maxOpen: 0, closed: 0 };
  let index = 0;
  const open = async (): Promise<SupervisedSession> => {
    const step = plan[Math.min(index++, plan.length - 1)]!;
    if (step.fail) throw step.fail;
    assert.equal(record.open, 0, 'a second session opened before the first one closed');
    record.opened += 1;
    record.maxOpen = Math.max(record.maxOpen, ++record.open);
    const controller = new AbortController();
    if (step.lifetimeMs !== undefined) setTimeout(() => controller.abort(), step.lifetimeMs);
    return {
      signal: controller.signal, epoch: String(record.opened), state: step.state,
      async close() {
        await delay(step.closeMs ?? 1);
        record.open -= 1;
        record.closed += 1;
      },
    };
  };
  return { open, record };
}

test('the default ladder is 1, 2, 5, 10 and 30 s', () => {
  assert.deepEqual(BACKOFF_MS, [1_000, 2_000, 5_000, 10_000, 30_000]);
});

test('the supervisor caps its backoff, resets it after a healthy session and closes on shutdown', { timeout: 5_000 }, async () => {
  const { open, record } = sessions([
    { lifetimeMs: 0 }, { lifetimeMs: 0 }, { lifetimeMs: 0 }, { lifetimeMs: 0 }, { lifetimeMs: 60 }, { lifetimeMs: 0 }, {},
  ]);
  const lines: string[] = [];
  const shutdown = new AbortController();
  const result = supervise({
    open, signal: shutdown.signal, log: line => lines.push(line), backoffMs: [1, 2, 3], healthyMs: 50, closeTimeoutMs: 1_000,
  });
  while (record.opened < 7) await delay(5);
  shutdown.abort();
  assert.equal(await result, 'stopped');
  assert.deepEqual(lines.map(line => /delay_ms=(\d+)/.exec(line)?.[1]), ['1', '2', '3', '3', '1', '2']);
  assert(lines.every(line => line.endsWith('reason=core_closed')));
  assert.deepEqual([record.maxOpen, record.open, record.closed], [1, 0, 7]);
});

const away = () => ({ fail: new Error('core_peer_not_authenticated') });

async function delays(steps: Parameters<typeof sessions>[0], coreStartMs?: number) {
  const { open } = sessions([...steps, { lifetimeMs: 0, state: 'authentication_required' }]);
  const lines: string[] = [];
  await supervise({
    open, signal: new AbortController().signal, log: line => lines.push(line), backoffMs: [1, 2, 3, 4], closeTimeoutMs: 1_000,
    ...(coreStartMs !== undefined && { coreStartMs }),
  });
  return lines.map(line => /delay_ms=(\d+)/.exec(line)?.[1]).join(' ');
}

test('while Core starts, the leaf keeps to the first two delays', { timeout: 5_000 }, async () => {
  assert.equal(await delays(Array.from({ length: 6 }, away)), '1 2 2 2 2 2');
});

test('a Core that stays away gets the full ladder after the start window', { timeout: 5_000 }, async () => {
  assert.equal(await delays(Array.from({ length: 5 }, away), 0), '1 2 3 4 4');
});

test('waiting for Core does not lengthen or reset the ladder of other failures', { timeout: 5_000 }, async () => {
  const lost = { lifetimeMs: 0, state: 'disconnected' as const };
  assert.equal(await delays([lost, lost, away(), away(), away(), lost, away(), lost]), '1 2 1 2 2 3 1 4');
});

test('open failures retry with a stable reason and authentication required stops permanently', { timeout: 5_000 }, async () => {
  const failing = Object.assign(new Error('connect ENOENT /private/path'), { code: 'ENOENT' });
  const { open, record } = sessions([
    { fail: new Error('core_peer_not_authenticated') }, { fail: failing }, { lifetimeMs: 0, state: 'disconnected' },
    { lifetimeMs: 0, state: 'authentication_required' }, {},
  ]);
  const lines: string[] = [];
  const result = await supervise({
    open, signal: new AbortController().signal, log: line => lines.push(line), backoffMs: [1], closeTimeoutMs: 1_000,
  });
  assert.equal(result, 'authentication_required');
  assert.deepEqual(lines.map(line => line.split(' ').at(-1)),
    ['reason=core_peer_not_authenticated', 'reason=ENOENT', 'reason=provider_disconnected']);
  assert.deepEqual([record.opened, record.closed, record.open], [2, 2, 0]);
});

test('a session that does not finish closing rejects so the service manager can stop it', { timeout: 5_000 }, async () => {
  const { open } = sessions([{ lifetimeMs: 0, closeMs: 200 }]);
  await assert.rejects(supervise({
    open, signal: new AbortController().signal, log: () => {}, backoffMs: [1], closeTimeoutMs: 20,
  }), { message: 'session_close_timeout' });
});

test('a failure detail is one bounded quoted line without WhatsApp IDs or phone numbers', () => {
  const error = new Error('Failed for 905551234567@c.us in 120363000000000000@g.us and 1234@lid\n\tline two\u2028x');
  assert.equal(failureDetail(error), JSON.stringify('Error: Failed for <wid> in <wid> and <wid> line two x'));
  assert.equal(failureDetail(new Error('pid 974859 kept, number 4915112345678 hidden')),
    JSON.stringify('Error: pid 974859 kept, number <digits> hidden'));
  const long = JSON.parse(failureDetail(new TypeError('x'.repeat(5000)))) as string;
  assert.equal(long.length, FAILURE_DETAIL_LIMIT + 3);
  assert(long.startsWith('TypeError: x'));
  assert.equal(failureDetail('plain'), '"plain"');
  assert(!failureDetail(new Error('a\r\nb')).includes('\n'));
});

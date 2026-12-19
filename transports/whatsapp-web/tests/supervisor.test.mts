import assert from 'node:assert/strict';
import { setTimeout as delay } from 'node:timers/promises';
import { test } from 'node:test';
import type { SessionState } from '../../../tests/contracts/whatsapp/v1/bindings.mjs';
import { BACKOFF_MS, supervise, type SupervisedSession } from '../src/supervisor.mjs';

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

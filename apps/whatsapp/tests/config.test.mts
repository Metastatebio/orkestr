import assert from 'node:assert/strict';
import { chmod, mkdir, readFile, symlink, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { test, type TestContext } from 'node:test';
import { LeafConfigError, loadLeafConfig, normalizeFingerprint } from '../src/config.mjs';
import { EXIT_CONFIG, runLeaf } from '../src/launcher.mjs';
import { syntheticTls, temporaryDirectory } from './harness.mjs';

type Config = Record<string, Record<string, unknown> | unknown>;

async function fixture(t: TestContext) {
  const dir = await temporaryDirectory(t);
  const tls = await syntheticTls(dir);
  for (const name of ['acks', 'state']) await mkdir(join(dir, name), { mode: 0o700 });
  const config = () => ({
    format: 'orkestr-whatsapp-leaf-v1', account_id: 'synthetic-account', own_id: '123@c.us', timeout_ms: 30_000,
    core: {
      socket: join(dir, 'leaf.sock'), server_name: 'core.whatsapp.example.invalid',
      server_certificate_sha256: tls.coreFingerprint, ca_certificate: tls.ca,
      client_certificate: tls.leafCert, client_private_key: tls.leafKey,
    },
    profile: { directory: join(dir, 'profile'), client_id: 'fixture', chrome_executable: process.execPath },
    ack_correlation_directory: join(dir, 'acks'),
    recovery: { state_directory: join(dir, 'state'), cut_cursor: null, max_messages_per_chat: 50 },
  } as Config);
  const path = join(dir, 'leaf.json');
  const load = async (value: Config) => {
    await writeFile(path, JSON.stringify(value));
    return loadLeafConfig(path);
  };
  return { dir, tls, config, load, path };
}

async function refused(load: Promise<unknown>, field: string, reason: string) {
  await assert.rejects(load, (error: unknown) => {
    assert(error instanceof LeafConfigError);
    assert.deepEqual([error.field, error.reason], [field, reason]);
    return true;
  });
}

test('a valid configuration maps the Core fingerprint to Node form and reads the TLS material', async t => {
  const { tls, config, load } = await fixture(t);
  const hex = tls.coreFingerprint.replaceAll(':', '');
  for (const form of [hex.toLowerCase(), hex, tls.coreFingerprint.toLowerCase(), tls.coreFingerprint]) {
    const value = config();
    (value.core as Record<string, unknown>).server_certificate_sha256 = form;
    const loaded = await load(value);
    assert.equal(loaded.core.fingerprint256, tls.coreFingerprint);
    assert.deepEqual(loaded.core.key, await readFile(tls.leafKey));
    assert.deepEqual(loaded.core.cert, await readFile(tls.leafCert));
    assert.deepEqual(loaded.recovery, { stateDirectory: (value.recovery as Record<string, unknown>).state_directory, cutCursor: null, maxMessagesPerChat: 50 });
  }
  assert.throws(() => normalizeFingerprint(`${hex.slice(2)}:`), LeafConfigError);
});

test('configuration refuses relative paths, unknown fields and malformed values', async t => {
  const { dir, config, load } = await fixture(t);
  const cases: [(value: Config & { core: Record<string, unknown>; recovery: Record<string, unknown>; profile: Record<string, unknown> }) => void, string, string][] = [
    [value => { value.core.socket = 'run/leaf.sock'; }, 'core.socket', 'absolute_path_required'],
    [value => { value.core.client_private_key = 'leaf.key'; }, 'core.client_private_key', 'absolute_path_required'],
    [value => { value.profile.directory = `${dir}/../profile`; }, 'profile.directory', 'absolute_path_required'],
    [value => { value.recovery.cut_cursor = 'cut-cursor.json'; }, 'recovery.cut_cursor', 'absolute_path_required'],
    [value => { value.ack_correlation_directory = 'acks'; }, 'ack_correlation_directory', 'absolute_path_required'],
    [value => { value.unexpected = true; }, 'unexpected', 'unknown_field'],
    [value => { value.core.passphrase = 'synthetic'; }, 'core.passphrase', 'unknown_field'],
    [value => { value.recovery['Bad Key'] = 1; }, 'recovery.?', 'unknown_field'],
    [value => { delete value.recovery.max_messages_per_chat; }, 'recovery.max_messages_per_chat', 'missing_field'],
    [value => { value.format = 'orkestr-whatsapp-leaf-v2'; }, 'format', 'unsupported_format'],
    [value => { value.core.server_certificate_sha256 = 'ab'.repeat(31); }, 'core.server_certificate_sha256', 'sha256_fingerprint_required'],
    [value => { value.own_id = '123@g.us'; }, 'own_id', 'invalid_value'],
    [value => { value.timeout_ms = '30000'; }, 'timeout_ms', 'integer_out_of_range'],
    [value => { value.core.client_private_key = join(dir, 'core.key'); }, 'core.client_private_key', 'certificate_key_mismatch'],
  ];
  for (const [mutate, field, reason] of cases) {
    const value = config() as Parameters<typeof mutate>[0];
    mutate(value);
    await refused(load(value), field, reason);
  }
  await refused(loadLeafConfig(undefined), 'ORKESTR_WA_LEAF_CONFIG', 'absolute_path_required');
  await refused(loadLeafConfig('leaf.json'), 'ORKESTR_WA_LEAF_CONFIG', 'absolute_path_required');
});

test('configuration refuses a group- or world-readable or linked private key and shared directories', async t => {
  const { dir, tls, config, load } = await fixture(t);
  for (const mode of [0o640, 0o604, 0o660]) {
    await chmod(tls.leafKey, mode);
    await refused(load(config()), 'core.client_private_key', 'owner_only_permissions_required');
  }
  await chmod(tls.leafKey, 0o600);
  const linked = join(dir, 'linked.key');
  await symlink(tls.leafKey, linked);
  const value = config() as { core: Record<string, unknown> };
  value.core.client_private_key = linked;
  await refused(load(value), 'core.client_private_key', 'regular_file_required');
  await chmod(join(dir, 'state'), 0o750);
  await refused(load(config()), 'recovery.state_directory', 'owner_only_permissions_required');
});

test('an invalid configuration exits 78 and logs only the field and reason', async t => {
  const { tls, config, path } = await fixture(t);
  await chmod(tls.leafKey, 0o644);
  await writeFile(path, JSON.stringify(config()));
  const lines: string[] = [];
  const code = await runLeaf({ env: { ORKESTR_WA_LEAF_CONFIG: path }, signal: new AbortController().signal, log: line => lines.push(line) });
  assert.equal(code, EXIT_CONFIG);
  assert.deepEqual(lines, ['ALERT whatsapp_leaf config_invalid field=core.client_private_key reason=owner_only_permissions_required']);
});

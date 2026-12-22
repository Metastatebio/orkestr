import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { digest } from './support.mjs';
import { fixtureSource } from './worker-artifacts.mjs';

const modules = ['owned_execution_http.py', 'owned_native_probe.py', 'worker_execution_http.py',
  'worker_control_http.py', 'worker_tasks_http.py', 'worker_execution_peer.py', 'worker_task_peer.py',
  'owned_execution_peer.py'];
const brokerModules = ['server.py', 'configuration.py', 'protocol.py', 'plan_projection.py', 'transport.py',
  'codex_bootstrap.py', 'reaping.py'];

async function repository(t) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'orkestr-worker-artifacts-'));
  t.after(() => fs.rm(root, { recursive: true, force: true }));
  const git = (...args) => execFileSync('git', ['-C', root, '-c', 'user.name=Fixture',
    '-c', 'user.email=fixture@example.invalid', '-c', 'commit.gpgSign=false', ...args], { encoding: 'utf8' }).trim();
  git('init', '-q');
  const write = async (name, text) => {
    await fs.mkdir(path.join(root, path.dirname(name)), { recursive: true });
    await fs.writeFile(path.join(root, name), text);
  };
  for (const name of modules) await write(`tests/${name}`, `# synthetic ${name}\n`);
  const files = Object.fromEntries(brokerModules.map(name => [name, digest(Buffer.from(`# broker ${name}\n`))]));
  for (const name of brokerModules) await write(`provider-broker/${name}`, `# broker ${name}\n`);
  await write('provider-broker/codex-package.json', JSON.stringify({ files }, null, 2) + '\n');
  const commit = message => { git('add', '-A'); git('commit', '-qm', message); return git('rev-parse', 'HEAD'); };
  return { root, git, write, commit };
}

const artifact = (root, sha) => ({ fixture: { path: root, repository: root, source_sha: sha },
  server: { source_sha: sha }, ui: { source_sha: sha } });

test('fixture source verifies broker/ and the earlier provider-broker/ layout', async t => {
  const repo = await repository(t);
  const earlier = repo.commit('provider-broker layout');
  const before = await fixtureSource(artifact(repo.root, earlier));
  assert.equal(Object.keys(before.hashes).length, 16);
  assert.ok(Object.keys(before.hashes).includes('provider-broker/server.py'));
  repo.git('mv', 'provider-broker', 'broker');
  const current = repo.commit('broker layout');
  const after = await fixtureSource(artifact(repo.root, current));
  assert.equal(Object.keys(after.hashes).length, 16);
  assert.deepEqual(Object.keys(after.hashes).filter(name => name.startsWith('broker/')).sort(),
    [...brokerModules, 'codex-package.json'].map(name => `broker/${name}`).sort());
  assert.deepEqual(Object.values(after.hashes).sort(), Object.values(before.hashes).sort());
});

test('fixture source refuses untracked bytes and a stale broker inventory in either layout', async t => {
  const repo = await repository(t);
  const earlier = repo.commit('provider-broker layout');
  await repo.write('provider-broker/server.py', '# changed after commit\n');
  await assert.rejects(fixtureSource(artifact(repo.root, earlier)), /fixture_tracked_source_mismatch/);
  repo.git('checkout', '-q', '--', 'provider-broker/server.py');
  repo.git('mv', 'provider-broker', 'broker');
  await repo.write('broker/codex-package.json', JSON.stringify({ files: { 'server.py': digest(Buffer.from('other')) } }));
  const stale = repo.commit('broker layout with a stale inventory');
  await assert.rejects(fixtureSource(artifact(repo.root, stale)), /broker_inventory_mismatch/);
});

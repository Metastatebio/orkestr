// Bind every imported synthetic fixture/broker module to the selected Git commit.
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import { promisify } from 'node:util';
import { digest } from './support.mjs';
const exec = promisify(execFile);
const modules = ['owned_execution_http.py', 'owned_native_probe.py', 'worker_execution_http.py',
  'worker_control_http.py', 'worker_tasks_http.py', 'worker_execution_peer.py', 'worker_task_peer.py',
  'owned_execution_peer.py'].map(name => `tests/${name}`);
const brokerFiles = ['server.py', 'configuration.py', 'protocol.py', 'plan_projection.py', 'transport.py',
  'codex_bootstrap.py', 'reaping.py', 'codex-package.json'];

// The pinned commit's broker directory: broker/, or provider-broker/ in sources from before the move.
async function brokerDirectory(fixture, environment) {
  const kind = await exec('/usr/bin/git', ['-C', fixture.repository, 'cat-file', '-t', `${fixture.source_sha}:broker`],
    { env: environment, encoding: 'utf8' }).catch(() => null);
  return kind?.stdout.trim() === 'tree' ? 'broker' : 'provider-broker';
}

export async function fixtureSource(artifact) {
  const fixture = artifact.fixture;
  assert(fixture && path.isAbsolute(fixture.path) && path.isAbsolute(fixture.repository), 'fixture_source_required');
  assert.equal(fixture.source_sha, artifact.server.source_sha, 'fixture_server_source_mismatch');
  assert.equal(artifact.ui.source_sha, artifact.server.source_sha, 'matching_ui_server_pair_required');
  const hashes = {};
  const environment = { PATH: '/usr/bin:/bin', LC_ALL: 'C', GIT_CONFIG_NOSYSTEM: '1',
    GIT_CONFIG_GLOBAL: '/dev/null', GIT_NO_REPLACE_OBJECTS: '1', GIT_GRAFT_FILE: '/dev/null',
    GIT_CONFIG_COUNT: '1', GIT_CONFIG_KEY_0: 'advice.graftFileDeprecated', GIT_CONFIG_VALUE_0: 'false' };
  const directory = await brokerDirectory(fixture, environment);
  const broker = brokerFiles.map(name => `${directory}/${name}`);
  for (const name of [...modules, ...broker]) {
    const file = path.join(fixture.path, name);
    const stat = await fs.lstat(file);
    assert(stat.isFile() && !stat.isSymbolicLink(), 'regular_fixture_source_required');
    const actual = await fs.readFile(file);
    assert(actual.length <= 1024 * 1024, 'fixture_source_bound');
    const tracked = await exec('/usr/bin/git', ['-C', fixture.repository, 'cat-file', 'blob',
      `${fixture.source_sha}:${name}`], { env: environment, encoding: 'buffer', maxBuffer: 1024 * 1024 });
    assert.equal(digest(actual), digest(tracked.stdout), 'fixture_tracked_source_mismatch');
    hashes[name] = digest(actual);
  }
  const inventory = JSON.parse(await fs.readFile(path.join(fixture.path, directory, 'codex-package.json')));
  for (const [name, sha] of Object.entries(inventory.files)) {
    assert.equal(hashes[`${directory}/${name}`], sha, 'broker_inventory_mismatch');
  }
  return { path: fixture.path, source_sha: fixture.source_sha, hashes };
}

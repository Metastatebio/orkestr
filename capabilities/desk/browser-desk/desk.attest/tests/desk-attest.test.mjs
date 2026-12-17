import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import * as fs from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { runInNewContext } from 'node:vm';
import { accountIdentity, canonicalJSON, isolationEvidence, parseEnv, run, serializeEnv, v1Valid } from '../orkestr-desk-attest';

const SLUG = 'example-desk';
const RID = `local:admin:${SLUG}`;
const THREAD = '00000000-0000-4000-8000-000000000001';
const PROFILE = '/srv/desks/example-desk';
const PORT = 19326;
const DISPLAY = ':105';
const OWNER = 'example-desk-browser.service';
const XVFB = 'example-desk-xvfb.service';
const BINDINGS = 'ORKESTR_DESKTOP_ENFORCED_BINDINGS_JSON';
const ATTESTATIONS = 'ORKESTR_DESKTOP_ACCOUNT_ATTESTATIONS_JSON';
const MAX_AGE = 'ORKESTR_DESKTOP_ATTESTATION_MAX_AGE_MS';
const BOOT_ID = '00000000-0000-4000-8000-000000000002';
const DAY = 86_400_000;
const NOW = Date.parse('2026-12-07T08:15:12.345Z');
const ACCOUNT_URL = 'https://www.linkedin.com/in/example-user/';
const hash = text => createHash('sha256').update(text, 'utf8').digest('hex');
const ACCOUNT_HASH = hash(ACCOUNT_URL);
const WS_URL = `ws://127.0.0.1:${PORT}/devtools/page/test-page`;
const FEED = { type: 'page', url: 'https://www.linkedin.com/feed/?test-query=value#fragment', webSocketDebuggerUrl: WS_URL };
const IDENTITY = { host: 'www.linkedin.com', path: '/feed/', navNames: ['Example User'], cardPaths: ['/in/Example-User'] };
const OTHER = 'local:admin:other-desk';

function entry(overrides) {
  return {
    status: 'verified', attestationId: 'old-attestation', resourceId: RID, ownerUserId: 'admin',
    boundaryId: 'local', verifier: 'fixture', verifiedAt: '2026-08-09T01:00:00Z',
    expiresAt: '2026-09-08T01:00:00Z', isolationAttested: true, requiresVisibleNoVnc: true,
    brokerVersion: 'desktop-broker.v1', canonicalAccountRefHash: ACCOUNT_HASH, isolationEvidenceHash: '0'.repeat(64),
    ...overrides,
  };
}

function binding(resourceId = RID) {
  return { threadId: THREAD, resourceId };
}

function envText(attestations, bindings = [binding()]) {
  return `${BINDINGS}='${JSON.stringify(bindings)}'\n${ATTESTATIONS}='${JSON.stringify(attestations)}'\n`;
}

function cgroup(unit) {
  return `0::/system.slice/${unit}\n`;
}

function argv(...args) {
  return args.join('\0') + '\0';
}

function enoent() {
  return Object.assign(new Error(), { code: 'ENOENT' });
}

async function fixture(t, options = {}) {
  const dir = await fs.mkdtemp(path.join(tmpdir(), 'desk-attest-test-'));
  t.after(() => fs.rm(dir, { recursive: true, force: true }));
  const envFile = path.join(dir, 'desk.env');
  const stateDir = path.join(dir, 'state');
  const attestations = options.attestations ?? { [RID]: entry() };
  const initialText = options.text ?? envText(attestations, options.bindings);
  await fs.writeFile(envFile, initialText, { mode: 0o600 });

  const desk = {
    slug: SLUG, type: 'desktop', cdp_url: `http://127.0.0.1:${PORT}`, profile_path: PROFILE,
    owner_service: OWNER.slice(0, -8), service_units: [OWNER, XVFB], ...options.desk,
  };
  const sessions = [desk, ...(options.otherDesks ?? []).map(other => ({
    type: 'desktop', cdp_url: null, profile_path: null, owner_service: null, service_units: [], ...other,
  }))];
  const properties = {
    [`${OWNER}/User`]: 'desk-user\n',
    [`${OWNER}/Environment`]: `"UNRELATED=words DISPLAY=:7" DISPLAY=${DISPLAY}\n`,
    [`${XVFB}/ExecStart`]: `{ path=/usr/bin/Xvfb ; argv[]=/usr/bin/Xvfb ${DISPLAY} -screen 0 1280x720x24 ; }\n`,
    'orkestr-ui.service/MainPID': '50\n',
    ...options.properties,
  };
  const procFiles = {
    '/proc/101/cmdline': argv('/usr/bin/chrome', '--user-data-dir', PROFILE, `--remote-debugging-port=${PORT}`),
    '/proc/101/cgroup': cgroup(OWNER),
    '/proc/102/cmdline': argv('/usr/bin/Xvfb', DISPLAY),
    '/proc/102/cgroup': cgroup(XVFB),
    '/proc/50/environ': argv('IRRELEVANT=opaque', `${ATTESTATIONS}=${JSON.stringify(options.running ?? attestations)}`,
      ...(options.maxAge === undefined ? [] : [`${MAX_AGE}=${options.maxAge}`])),
    ...options.procFiles,
  };
  const commands = [];
  const evals = [];
  const notifications = [];
  const clock = { now: NOW };
  const deps = {
    async exec(file, args) {
      commands.push([file, ...args]);
      if (file === '/usr/sbin/runuser') {
        assert.deepEqual(args, [
          '-u', 'openclaw', '--', '/usr/bin/env', '-i', 'PATH=/usr/bin:/bin', 'HOME=/home/openclaw',
          'PYTHONDONTWRITEBYTECODE=1', '/usr/local/bin/browserctl', 'list', '--json',
        ]);
        return options.registry ?? JSON.stringify({ ok: true, sessions });
      }
      if (file === '/usr/bin/ss') {
        assert.deepEqual(args, ['-Hltnp', `sport = :${PORT}`]);
        return options.ss ?? `LISTEN 0 10 127.0.0.1:${PORT} 0.0.0.0:* users:(("chrome",pid=101,fd=43))\n`;
      }
      if (file === '/usr/bin/systemctl') {
        const [operation, propertyFlag, property, valueFlag, unit] = args;
        assert.deepEqual([operation, propertyFlag, valueFlag], ['show', '-p', '--value']);
        assert.ok(Object.hasOwn(properties, `${unit}/${property}`), `Unexpected property ${unit}/${property}`);
        return properties[`${unit}/${property}`];
      }
      assert.fail(`Unexpected exec ${file}`);
    },
    async readFile(file, ...args) {
      if (file === '/etc/passwd') return 'desk-user:x:1001:1002::/nonexistent:/bin/false\n';
      if (file === '/proc/sys/kernel/random/boot_id') return BOOT_ID + '\n';
      if (Object.hasOwn(procFiles, file)) return procFiles[file];
      if (file.startsWith(dir + '/')) return fs.readFile(file, ...args);
      throw enoent();
    },
    async readdir(file) {
      assert.equal(file, '/proc');
      return options.pids ?? ['101', '102', 'self'];
    },
    async realpath(file) {
      if (Object.hasOwn(options.realpaths ?? {}, file)) {
        const real = options.realpaths[file];
        if (real === null) throw enoent();
        if (real instanceof Error) throw real;
        return real;
      }
      return file;
    },
    async readlink(file) {
      if (Object.hasOwn(options.links ?? {}, file)) return options.links[file];
      throw enoent();
    },
    async stat(file, flags) {
      assert.deepEqual(flags, { bigint: true });
      if (Object.hasOwn(options.processStats ?? {}, file)) {
        const stat = options.processStats[file];
        if (stat === null) throw enoent();
        if (stat instanceof Error) throw stat;
        return stat;
      }
      if (file === (options.realpaths?.[PROFILE] ?? PROFILE)) return deps.lstat(PROFILE, flags);
      return { dev: 42n, ino: 1n };
    },
    async lstat(file, flags) {
      assert.deepEqual(flags, { bigint: true });
      if (file !== PROFILE) {
        assert.equal(file, envFile);
        return fs.lstat(file, flags);
      }
      return {
        isDirectory: () => !options.symlink, isSymbolicLink: () => Boolean(options.symlink),
        uid: 1001n, gid: 1002n, mode: 0o40700n, dev: 42n, ino: 9007199254740993n, ...options.stat,
      };
    },
    cdp: {
      async list(port) {
        assert.equal(port, PORT);
        return options.targets ?? [FEED];
      },
      async evaluate(ws, expression) {
        assert.equal(ws, WS_URL);
        evals.push(expression);
        return options.identity ?? IDENTITY;
      },
    },
    now: () => clock.now,
    pidAlive: pid => pid === 123,
    async notify(args) {
      notifications.push(args);
      if (options.notifyFails?.(args)) throw new Error('test failure');
    },
  };
  const invoke = (command, ...args) =>
    run([command, ...args, '--json', '--env-file', envFile], deps, stateDir);
  return { envFile, stateDir, initialText, invoke, deps, commands, evals, notifications, clock };
}

test('env parsing and serialization preserve quoting, spacing, order and line endings', () => {
  const text = `# comment\r\n${BINDINGS}='[ {"threadId":"${THREAD}","resourceId":"${RID}"} ]'\r\n`
    + `${ATTESTATIONS}=' { "${OTHER}" : { "array": [1, {"value":"},\\\""}] } , "${RID}": null } '\r\n`;
  const parsed = parseEnv(text);
  assert.deepEqual(parsed.bindings, [binding()]);
  assert.equal(serializeEnv(parsed), text);
  const updated = serializeEnv(parsed, RID, { value: 'replacement' });
  assert.equal(updated, text.replace('null', '{"value":"replacement"}'));
  assert.throws(() => serializeEnv(parsed, RID, { value: "invalid'quote" }), /apostrophe/);
  assert.throws(() => parseEnv(text + `${ATTESTATIONS}='{}'\n`), /env_key_duplicate/);
  assert.throws(() => parseEnv(envText({}).replace('{}', `{"${RID}":{},"${RID}":{}}`)), /env_invalid/);
  assert.equal(serializeEnv(parseEnv(text.trimEnd())), text.trimEnd());
});

test('all commands refuse duplicate env key assignments including systemd-compatible whitespace', async t => {
  const original = envText({ [RID]: entry() });
  for (const [prefix, separator] of [['', '='], [' \t', '='], ['export ', '='], [' \t export\t', '='], ['', ' =']]) {
    for (const key of [BINDINGS, ATTESTATIONS]) {
      const extra = `${prefix}${key}${separator}'{}'\n`;
      assert.throws(() => parseEnv(extra + original), /env_key_duplicate/);
      assert.throws(() => parseEnv(original + extra), /env_key_duplicate/);
    }
  }
  const f = await fixture(t, { text: original + ` \t${ATTESTATIONS}='{}'\n` });
  for (const command of ['check', 'renew', 'status']) {
    const result = await f.invoke(command, ...(command === 'status' ? [] : [SLUG]));
    assert.equal(result.code, 2);
    assert.deepEqual(result.output.failures, ['env_key_duplicate']);
  }
  assert.deepEqual(f.commands, []);
});

test('canonical JSON sorts keys recursively and retains array order', () => {
  const expected = '{"10":10,"2":2,"a":[2,1],"z":{"a":"é","b":1}}';
  assert.equal(canonicalJSON({ z: { b: 1, a: 'é' }, 2: 2, 10: 10, a: [2, 1] }), expected);
  assert.equal(canonicalJSON({ 10: 10, a: [2, 1], 2: 2, z: { a: 'é', b: 1 } }), expected);
});

test('account-v1 lowercases the vanity and hashes the canonical synthetic URL', () => {
  const identity = accountIdentity({ ...IDENTITY, cardPaths: ['/in/Example-User/', '/in/example-user'] });
  assert.deepEqual(identity, { vanity: 'example-user', url: ACCOUNT_URL, accountRefHash: ACCOUNT_HASH });
  assert.equal(accountIdentity({ ...IDENTITY, navNames: [] }), null);
  assert.equal(accountIdentity({ ...IDENTITY, cardPaths: ['/in/-'] }), null);
});

test('check derives legacy evidence from verified facts and evaluates the DOM once', async t => {
  const f = await fixture(t);
  const { code, output } = await f.invoke('check', SLUG);
  assert.equal(code, 0, JSON.stringify(output));
  assert.equal(output.isolation, 'legacy_rederived');
  assert.equal(output.facts.threadId, THREAD);
  assert.equal(output.facts.accountRefHash, ACCOUNT_HASH);
  assert.deepEqual(output.facts.profileDir, { uid: 1001, gid: 1002, mode: '0700', dev: '42', ino: '9007199254740993' });
  const expectedJSON = '{"accountRefHash":"' + ACCOUNT_HASH + '","cdpPort":19326,"display":":105",'
    + '"exclusive":true,"profileDir":{"dev":"42","gid":1002,"ino":"9007199254740993","mode":"0700","uid":1001},'
    + '"resourceId":"local:admin:example-desk","slug":"example-desk","unixUser":"desk-user",'
    + '"userDataDir":"/srv/desks/example-desk","userDataDirReal":"/srv/desks/example-desk","version":"isolation-v2"}';
  assert.equal(output.facts.isolationEvidenceHash, hash(expectedJSON));
  assert.deepEqual(output.facts.targets, [{ host: 'www.linkedin.com', path: '/feed/' }]);
  assert.equal(f.evals.length, 1);
  assert.ok(!JSON.stringify(output).includes('Example User'));

  const nav = { getAttribute: () => 'Example User, Me' };
  const link = {
    // innerText's first line is the visible name; textContent also carries hidden helper text.
    href: ACCOUNT_URL, innerText: 'Example User\nSome headline', textContent: 'Example User  Some headline hidden helper text',
    getAttribute: () => 'View Example User profile', querySelectorAll: () => [],
  };
  // Late-2026 layout: no #global-nav, the Me control lives in <header>.
  const header = { querySelectorAll: selector => (assert.equal(selector, '[aria-label]'), [nav]) };
  const document = { querySelector: selector => (selector === 'header' ? header : null), querySelectorAll: selector => {
    const card = { querySelectorAll: () => [link] };
    return [card, card, card, { querySelectorAll: () => assert.fail('Only the first three cards are read') }];
  } };
  const result = runInNewContext(f.evals[0], { document, location: { host: IDENTITY.host, pathname: '/feed/' }, URL });
  assert.deepEqual(JSON.parse(JSON.stringify(result)), { ...IDENTITY, cardPaths: Array(3).fill('/in/example-user') });
});

test('check refuses zero or two distinct vanities', async t => {
  for (const cardPaths of [[], ['/in/example-user', '/in/other-user']]) {
    const f = await fixture(t, { identity: { ...IDENTITY, cardPaths } });
    const result = await f.invoke('check', SLUG);
    assert.equal(result.code, 2);
    assert.deepEqual(result.output.failures, ['account_unverifiable_identity']);
    assert.equal(result.output.facts.isolationEvidenceHash, undefined);
  }
});

test('check reports host and path only for targets without a LinkedIn feed page', async t => {
  const f = await fixture(t, { targets: [
    { ...FEED, type: 'iframe' },
    { type: 'page', url: 'https://user:password@example.test/page?private=value#private' },
    { type: 'page', url: 'https://ads.example.test/activityi;em=hashed-id;ord=1' },
  ] });
  const result = await f.invoke('check', SLUG);
  assert.equal(result.code, 2);
  assert.deepEqual(result.output.failures, ['account_unverifiable_no_feed_tab']);
  // iframes are not listed; ';' path parameters (ad identifiers) are cut.
  assert.deepEqual(result.output.facts.targets, [
    { host: 'example.test', path: '/page' }, { host: 'ads.example.test', path: '/activityi' },
  ]);
  assert.equal(f.evals.length, 0);
});

test('check refuses a non-loopback, wrong-port or non-page WebSocket endpoint', async t => {
  for (const ws of [WS_URL.replace('127.0.0.1', 'example.test'), WS_URL.replace(PORT, '19222'),
    WS_URL.replace('/page/', '/browser/'), WS_URL + '?redirect=1']) {
    const f = await fixture(t, { targets: [{ ...FEED, webSocketDebuggerUrl: ws }] });
    const result = await f.invoke('check', SLUG);
    assert.equal(result.code, 2);
    assert.deepEqual(result.output.failures, ['account_ws_url_invalid']);
    assert.equal(f.evals.length, 0);
  }
});

test('CDP transport sends one return-by-value Runtime.evaluate and closes the socket', async t => {
  const f = await fixture(t);
  const calls = [];
  t.mock.method(globalThis, 'fetch', async (url, options) => {
    calls.push(url);
    assert.equal(options.redirect, 'error');
    assert.ok(options.signal instanceof AbortSignal);
    return { ok: true, json: async () => [FEED] };
  });
  const original = globalThis.WebSocket;
  t.after(() => { globalThis.WebSocket = original; });
  globalThis.WebSocket = class extends EventTarget {
    static CLOSING = 2;
    readyState = 0;
    constructor(url) {
      super();
      calls.push(url);
      queueMicrotask(() => { this.dispatchEvent(new Event('open')); });
    }
    send(message) {
      const request = JSON.parse(message);
      calls.push(request);
      this.dispatchEvent(new MessageEvent('message', { data: JSON.stringify({
        id: request.id, result: { result: { value: IDENTITY } },
      }) }));
    }
    close() {
      this.readyState = 3;
      calls.push('close');
    }
  };
  delete f.deps.cdp;
  const result = await f.invoke('check', SLUG);
  assert.equal(result.code, 0, JSON.stringify(result.output));
  assert.equal(calls.length, 4);
  assert.deepEqual(calls.slice(0, 2), [`http://127.0.0.1:${PORT}/json/list`, WS_URL]);
  assert.equal(calls[2].method, 'Runtime.evaluate');
  assert.equal(calls[2].params.returnByValue, true);
  assert.match(calls[2].params.expression, /#global-nav/);
  assert.match(calls[2].params.expression, /querySelector\('header'\)/);
  assert.equal(calls[3], 'close');
});

test('check refuses an account different from the attested account', async t => {
  const f = await fixture(t, { identity: { ...IDENTITY, cardPaths: ['/in/other-user'] } });
  const result = await f.invoke('check', SLUG);
  assert.equal(result.code, 2);
  assert.deepEqual(result.output.failures, ['account_mismatch']);
});

test('check runs browserctl as the registry user and refuses malformed untrusted inventory', async t => {
  const clean = await fixture(t);
  assert.equal((await clean.invoke('check', SLUG)).code, 0);
  assert.deepEqual(clean.commands[0], [
    '/usr/sbin/runuser', '-u', 'openclaw', '--', '/usr/bin/env', '-i', 'PATH=/usr/bin:/bin',
    'HOME=/home/openclaw', 'PYTHONDONTWRITEBYTECODE=1', '/usr/local/bin/browserctl', 'list', '--json',
  ]);
  for (const options of [{ registry: 'null' }, { registry: '{"ok":true,"sessions":{}}' },
    { desk: { type: [] } }, { desk: { service_units: [3] } }, { desk: { slug: '../path' } },
    { desk: { cdp_url: {} } }, { desk: { profile_path: 0 } }, { desk: { owner_service: false } },
    { otherDesks: [{ slug: 'other-desk', profile_path: [] }] }]) {
    const f = await fixture(t, options);
    const result = await f.invoke('check', SLUG);
    assert.equal(result.code, 2);
    assert.deepEqual(result.output.failures, ['browserctl_unverifiable']);
    assert.equal(f.commands.length, 1);
    assert.equal(f.evals.length, 0);
  }
});

test('exclusivity reports the slugs with equal, nested or containing profiles, shared ports or displays', async t => {
  const f = await fixture(t, {
    otherDesks: [
      { slug: 'same-path', profile_path: '/srv/desks/alias' },
      { slug: 'inside', profile_path: PROFILE + '/inside' },
      { slug: 'parent', profile_path: '/srv/desks' },
      { slug: 'similar-prefix', profile_path: PROFILE + '-other' },
      { slug: 'same-port', cdp_url: `http://127.0.0.2:${PORT}` },
      { slug: 'same-display', service_units: [XVFB] },
      { slug: 'same-display-copy', service_units: [XVFB] },
      { slug: 'no-xvfb', service_units: ['other-browser.service'] },
    ],
    realpaths: { '/srv/desks/alias': PROFILE, [PROFILE + '/inside']: null },
  });
  const result = await f.invoke('check', SLUG);
  assert.equal(result.code, 2);
  assert.deepEqual(result.output.facts.conflicts, {
    profile: ['inside', 'parent', 'same-path'], port: ['same-port'], display: ['same-display', 'same-display-copy'],
  });
  assert.deepEqual(result.output.failures, ['exclusive_profile_conflict', 'exclusive_port_conflict', 'exclusive_display_conflict']);
  assert.equal(f.commands.filter(args => args.includes('ExecStart')).length, 1);
  assert.equal(f.evals.length, 0);
});

test('a symlinked profile fails; a symlinked ancestor is bound by its resolved path', async t => {
  const f = await fixture(t, { symlink: true });
  const result = await f.invoke('check', SLUG);
  assert.equal(result.code, 2);
  assert.ok(result.output.failures.includes('profile_path_is_symlink'));

  const plain = await (await fixture(t)).invoke('check', SLUG);
  const viaLink = await (await fixture(t, { realpaths: { [PROFILE]: '/srv/real-desk' } })).invoke('check', SLUG);
  assert.equal(viaLink.code, 0, JSON.stringify(viaLink.output));
  assert.equal(viaLink.output.facts.userDataDir, PROFILE);
  assert.equal(viaLink.output.facts.userDataDirReal, '/srv/real-desk');
  assert.notEqual(viaLink.output.facts.isolationEvidenceHash, plain.output.facts.isolationEvidenceHash);
});

test('check validates every listener PID and every listener address', async t => {
  const f = await fixture(t, {
    ss: `LISTEN 0 10 127.0.0.1:${PORT} 0.0.0.0:* users:(("chrome",pid=101,fd=43),("chrome",pid=103,fd=42))\n`
      + `LISTEN 0 10 0.0.0.0:${PORT} 0.0.0.0:* users:(("chrome",pid=101,fd=44))\n`,
    procFiles: { '/proc/103/cgroup': cgroup('other.service') },
  });
  const result = await f.invoke('check', SLUG);
  assert.equal(result.code, 2);
  assert.deepEqual(result.output.failures, ['cdp_listener_not_loopback', 'cdp_listener_wrong_cgroup']);
});

test('check validates cmdline profile and display processes independently of the listener', async t => {
  const f = await fixture(t, {
    pids: ['101', '102', '103', '104'],
    procFiles: {
      '/proc/101/cmdline': argv('/usr/bin/chrome', `--user-data-dir=${PROFILE}`, '--remote-debugging-port=1'),
      '/proc/103/cmdline': argv('/usr/bin/chrome', `--user-data-dir=${PROFILE}`),
      '/proc/103/cgroup': cgroup('other-browser.service'),
      '/proc/104/cmdline': argv('/usr/bin/Xvnc', DISPLAY),
      '/proc/104/cgroup': cgroup('other-xvnc.service'),
    },
  });
  const result = await f.invoke('check', SLUG);
  assert.equal(result.code, 2);
  assert.deepEqual(result.output.failures, ['profile_process_wrong_cgroup', 'display_process_wrong_cgroup', 'profile_process_wrong_port']);
});

test('live process scan detects port sharing outside the owner even when ss and the registry omit it', async t => {
  const f = await fixture(t, {
    pids: ['101', '102', '103'],
    procFiles: {
      '/proc/103/cmdline': argv('/usr/bin/chrome', '--remote-debugging-port', `0${PORT}`),
      '/proc/103/cgroup': cgroup('other-browser.service'),
    },
  });
  const result = await f.invoke('check', SLUG);
  assert.deepEqual(result.output.facts.listenerPids, [101]);
  assert.deepEqual(result.output.facts.conflicts, { profile: [], port: [], display: [] });
  assert.deepEqual(result.output.failures, ['cdp_process_wrong_cgroup']);
});

test('live process scan detects relative, nested, containing and inode-alias profile sharing', async t => {
  for (const [value, extra] of [
    ['example-desk', { links: { '/proc/103/cwd': '/srv/desks' } }],
    [`${PROFILE}/data`, {}],
    [path.dirname(PROFILE), {}],
    ['/srv/mount-alias', { processStats: { '/srv/mount-alias': { dev: 42n, ino: 9007199254740993n } } }],
  ]) {
    const f = await fixture(t, {
      pids: ['101', '102', '103'],
      procFiles: {
        '/proc/103/cmdline': argv('/usr/bin/chrome', '--user-data-dir', value),
        '/proc/103/cgroup': cgroup('other-browser.service'),
      },
      ...extra,
    });
    const result = await f.invoke('check', SLUG);
    assert.equal(result.code, 2);
    assert.deepEqual(result.output.failures, ['profile_process_wrong_cgroup'], value);
    assert.equal(f.evals.length, 0);
  }
});

test('live process scan fails closed when a candidate realpath or stat fails other than ENOENT', async t => {
  const eacces = () => Object.assign(new Error(), { code: 'EACCES' });
  for (const [value, extra] of [
    ['relative-dir', { links: { '/proc/103/cwd': '/work' }, realpaths: { '/work/relative-dir': eacces() } }],
    ['/different-profile', { realpaths: { '/different-profile': eacces() } }],
    ['/different-profile', { processStats: { '/different-profile': eacces() } }],
  ]) {
    const f = await fixture(t, {
      pids: ['101', '102', '103'],
      procFiles: { '/proc/103/cmdline': argv('/usr/bin/chrome', `--user-data-dir=${value}`) },
      ...extra,
    });
    const result = await f.invoke('check', SLUG);
    assert.equal(result.code, 2);
    assert.deepEqual(result.output.failures, ['profile_process_unverifiable']);
    assert.equal(f.evals.length, 0);
  }
});

test('a missing profile path is not ours unless it would sit inside or around our profile', async t => {
  // Gone process (cwd unreadable), missing absolute dir, and a dir that vanished between realpath and stat.
  for (const [value, extra] of [
    ['relative-dir', {}],
    ['/different-profile', { realpaths: { '/different-profile': null } }],
    ['/different-profile', { processStats: { '/different-profile': null } }],
  ]) {
    const f = await fixture(t, {
      pids: ['101', '102', '103'],
      procFiles: { '/proc/103/cmdline': argv('/usr/bin/chrome', `--user-data-dir=${value}`) },
      ...extra,
    });
    const result = await f.invoke('check', SLUG);
    assert.equal(result.code, 0, JSON.stringify(result.output.failures));
  }
  const nested = PROFILE + '/not-yet-created';
  const f = await fixture(t, {
    pids: ['101', '102', '103'],
    procFiles: { '/proc/103/cmdline': argv('/usr/bin/chrome', `--user-data-dir=${nested}`) },
    realpaths: { [nested]: null },
  });
  const result = await f.invoke('check', SLUG);
  assert.equal(result.code, 2);
  assert.ok(result.output.failures.some(name => name !== 'profile_process_unverifiable'), JSON.stringify(result.output.failures));
});

test('renew migrates the legacy entry and preserves the surrounding bytes, with a durable backup and audit', async t => {
  const otherEntry = `{ "attestationId" : "other-id", "extra" : {"inner":[1,2],"literal":"é"} }`;
  const oldEntry = JSON.stringify(entry());
  const oldText = `# preserved\r\n${ATTESTATIONS}=' { "${OTHER}" : ${otherEntry}, "${RID}" :  ${oldEntry} , "local:admin:last-desk" : {"n":2.5e+4} } '\r\n`
    + `${BINDINGS}='${JSON.stringify([binding()])}'`;
  const f = await fixture(t, { text: oldText });
  const inodeBefore = await fs.stat(f.envFile);
  const { code, output } = await f.invoke('renew', SLUG);
  assert.equal(code, 0, JSON.stringify(output));
  assert.equal(output.isolation, 'legacy_rederived');
  assert.equal(output.attestation.attestationId, 'ork-875-example-desk-20261207T081512Z');
  assert.equal(output.attestation.verifiedAt, '2026-12-07T08:15:12Z');
  assert.equal(output.attestation.expiresAt, '2027-01-06T08:15:12Z');
  assert.equal(output.attestation.accountScheme, 'account-v1');
  assert.equal(output.attestation.isolationScheme, 'isolation-v2');
  assert.equal(output.attestation.requiresVisibleNoVnc, true);
  assert.match(output.restart, /systemctl restart orkestr-ui/);
  const written = await fs.readFile(f.envFile, 'utf8');
  assert.equal(written, oldText.replace(oldEntry, JSON.stringify(output.attestation)));
  assert.equal(parseEnv(written).attestations[RID].canonicalAccountRefHash, ACCOUNT_HASH);
  assert.equal(await fs.readFile(output.backup, 'utf8'), oldText);

  const replaced = await fs.stat(f.envFile);
  assert.notEqual(replaced.ino, inodeBefore.ino);
  assert.equal(replaced.uid, inodeBefore.uid);
  assert.equal(replaced.gid, inodeBefore.gid);
  assert.equal(replaced.mode & 0o777, 0o600);
  assert.equal((await fs.stat(output.backup)).mode & 0o777, 0o600);
  assert.deepEqual((await fs.readdir(path.dirname(f.envFile))).sort(),
    [path.basename(f.envFile), path.basename(output.backup), 'state'].sort());
  assert.deepEqual(await fs.readdir(f.stateDir), ['log.jsonl']);
  const log = await fs.readFile(path.join(f.stateDir, 'log.jsonl'), 'utf8');
  const audit = JSON.parse(log.trimEnd());
  assert.equal(log.split('\n').length, 2);
  assert.equal(audit.backup, output.backup);
  assert.equal(audit.slug, SLUG);
  assert.equal(audit.ts, output.attestation.verifiedAt);
  assert.equal(audit.old.attestationId, 'old-attestation');
  assert.equal(audit.new.isolationEvidenceHash, output.attestation.isolationEvidenceHash);

  assert.equal((await f.invoke('check', SLUG)).output.isolation, 'match');
});

test('renew requires explicit reinstatement for revoked or non-isolated records and audits it', async t => {
  for (const old of [entry({ status: 'revoked' }), entry({ isolationAttested: false }), null]) {
    const f = await fixture(t, { attestations: { [RID]: old } });
    const refused = await f.invoke('renew', SLUG);
    assert.equal(refused.code, 2);
    assert.deepEqual(refused.output.failures, ['attestation_not_verified']);
    assert.deepEqual(f.commands, []);
    assert.deepEqual(await fs.readdir(f.stateDir), []);
    assert.equal(await fs.readFile(f.envFile, 'utf8'), f.initialText);

    if (old) {
      const restored = await f.invoke('renew', SLUG, '--reinstate');
      assert.equal(restored.code, 0, JSON.stringify(restored.output));
      assert.equal(restored.output.attestation.status, 'verified');
      assert.equal(restored.output.attestation.isolationAttested, true);
      const audit = JSON.parse(await fs.readFile(path.join(f.stateDir, 'log.jsonl'), 'utf8'));
      assert.equal(audit.reinstate, true);
      assert.equal(audit.old.attestationId, old.attestationId);
    }
  }
});

test('v2 evidence changes when a profile fact changes and renew is refused', async t => {
  const f = await fixture(t);
  const check = await f.invoke('check', SLUG);
  const previous = isolationEvidence(check.output.facts);
  assert.notEqual(isolationEvidence({ ...check.output.facts, profileDir: { ...check.output.facts.profileDir, ino: '123' } }), previous);
  const v2Text = envText({ [RID]: entry({ isolationScheme: 'isolation-v2', isolationEvidenceHash: previous }) });
  await fs.writeFile(f.envFile, v2Text);
  const lstat = f.deps.lstat;
  f.deps.lstat = async (file, flags) => {
    const stat = await lstat(file, flags);
    return file === PROFILE ? { ...stat, ino: 123n } : stat;
  };
  const result = await f.invoke('renew', SLUG);
  assert.equal(result.code, 2);
  assert.equal(result.output.isolation, 'changed');
  assert.deepEqual(result.output.failures, ['isolation_changed']);
  assert.equal(await fs.readFile(f.envFile, 'utf8'), v2Text);
  assert.deepEqual(await fs.readdir(f.stateDir), []);
});

test('a failed atomic rename leaves the original and backup intact and releases the lock', async t => {
  const f = await fixture(t);
  f.deps.rename = async () => { throw new Error('test rename failure'); };
  const result = await f.invoke('renew', SLUG);
  assert.equal(result.code, 1);
  assert.deepEqual(result.output.failures, ['env_replace_unverified']);
  assert.equal(await fs.readFile(f.envFile, 'utf8'), f.initialText);
  assert.equal(await fs.readFile(result.output.backup, 'utf8'), f.initialText);
  assert.deepEqual((await fs.readdir(path.dirname(f.envFile))).sort(),
    [path.basename(f.envFile), path.basename(result.output.backup), 'state'].sort());
  assert.deepEqual(await fs.readdir(f.stateDir), []);
});

test('renew refuses over 30 days and malformed CLI arguments without touching the host', async () => {
  const noAccess = { exec: assert.fail, readFile: assert.fail, lstat: assert.fail, mkdir: assert.fail };
  const days = await run(['renew', SLUG, '--days', '31', '--json'], noAccess);
  assert.equal(days.code, 2);
  assert.deepEqual(days.output.failures, ['renew_days_out_of_range']);
  assert.equal((await run(['check', SLUG, '--days', '2'], noAccess)).code, 64);
  assert.equal((await run(['check', SLUG, '--reinstate'], noAccess)).code, 64);
  assert.equal((await run(['status', '--reinstate'], noAccess)).code, 64);
  assert.equal((await run(['renew', '../bad/path'], noAccess)).code, 64);
});

test('renew honors the exclusive lock and refuses a concurrent operator edit', async t => {
  const f = await fixture(t);
  await fs.mkdir(f.stateDir);
  const lock = path.join(f.stateDir, '.lock');
  await fs.writeFile(lock, JSON.stringify({ pid: 123, boot_id: BOOT_ID }) + '\n');
  const busy = await f.invoke('renew', SLUG);
  assert.equal(busy.code, 2);
  assert.deepEqual(busy.output.failures, ['desk_attest_locked']);
  assert.equal(f.commands.length, 0);
  await fs.unlink(lock);
  const updated = '# concurrent edit\n' + f.initialText;
  const evaluate = f.deps.cdp.evaluate;
  f.deps.cdp.evaluate = async (...args) => {
    await fs.writeFile(f.envFile, updated);
    return evaluate(...args);
  };
  const result = await f.invoke('renew', SLUG);
  assert.equal(result.code, 2);
  assert.deepEqual(result.output.failures, ['env_changed_during_check']);
  assert.equal(await fs.readFile(f.envFile, 'utf8'), updated);
  assert.deepEqual(await fs.readdir(f.stateDir), []);
});

test('renew recovers dead-PID and prior-boot locks and serializes stale-lock recovery', async t => {
  for (const stale of [{ pid: 124, boot_id: BOOT_ID }, { pid: 123, boot_id: 'prior-boot' }]) {
    const f = await fixture(t);
    await fs.mkdir(f.stateDir);
    const file = path.join(f.stateDir, '.lock');
    await fs.writeFile(file, JSON.stringify(stale) + '\n');
    const evaluate = f.deps.cdp.evaluate;
    f.deps.cdp.evaluate = async (...args) => {
      assert.deepEqual(JSON.parse(await fs.readFile(file, 'utf8')), { pid: process.pid, boot_id: BOOT_ID });
      const contender = await f.invoke('status', '--alert');
      assert.equal(contender.code, 2);
      assert.deepEqual(contender.output.failures, ['desk_attest_locked']);
      return evaluate(...args);
    };
    const result = await f.invoke('renew', SLUG);
    assert.equal(result.code, 0, JSON.stringify(result.output));
    await assert.rejects(fs.access(file), { code: 'ENOENT' });
  }
});

function dated(verifiedDaysAgo, expiresInDays, id, resourceId = RID) {
  return entry({ resourceId, attestationId: id, verifiedAt: new Date(NOW - verifiedDaysAgo * DAY).toISOString(),
    expiresAt: new Date(NOW + expiresInDays * DAY).toISOString() });
}

test('status caps the effective lifetime and reports expiring, expired, missing and not_loaded', async t => {
  const healthy = 'local:admin:healthy';
  const expiring = 'local:admin:expiring';
  const missing = 'local:admin:missing';
  const entries = {
    [RID]: dated(31, 99, 'expired'), [expiring]: dated(23, 99, 'expiring', expiring),
    [healthy]: dated(1, 25, 'healthy', healthy),
  };
  const f = await fixture(t, {
    attestations: entries, running: { ...entries, [healthy]: dated(2, 24, 'old', healthy) },
    bindings: [binding(), binding(missing), binding(missing)],
  });
  const { code, output } = await f.invoke('status');
  assert.equal(code, 0);
  assert.equal(output.maxAgeMs, 30 * DAY);
  assert.equal(output.loaded, false);
  assert.equal(output.loadState, 'not_loaded');
  assert.deepEqual(output.items.map(row => [row.slug, row.state, row.daysLeft, row.loadState]), [
    [SLUG, 'expired', -1, undefined],
    ['expiring', 'expiring', 7, undefined],
    ['healthy', 'not_loaded', 25, 'not_loaded'],
    ['missing', 'missing', undefined, undefined],
  ]);
  assert.equal(output.items[0].effectiveExpiresAt, new Date(NOW - DAY).toISOString());
  assert.equal(output.items[2].effectiveExpiresAt, entries[healthy].expiresAt);
  assert.deepEqual(output.items.map(row => [row.file.state, row.running.state]), [
    ['expired', 'expired'], ['expiring', 'expiring'], ['ok', 'ok'], ['missing', 'missing'],
  ]);
  assert.equal(output.items[2].running.attestationId, 'old');
  assert.equal(f.notifications.length, 0);
});

test('v1Valid follows V1 normalization, identity, hash and time rules', () => {
  const resource = { id: RID, ownerUserId: 'admin', boundaryId: 'local' };
  const valid = dated(30, 2, 'id');
  const validate = record => v1Valid(record, resource, 30 * DAY, NOW);
  assert.equal(validate(valid), true);
  assert.equal(validate({ ...valid, status: '  VERIFIED ', resourceId: ` ${RID} `, ownerUserId: ' admin',
    boundaryId: 'local ', verifier: 123, attestationId: ' id ', isolationEvidenceHash: 'A'.repeat(32),
    canonicalAccountRefHash: 'F'.repeat(128), requiresVisibleNoVnc: null, brokerVersion: 'other' }), true);
  const invalid = [
    { status: 'revoked' }, { resourceId: OTHER }, { ownerUserId: 'other' }, { boundaryId: 'other' },
    { attestationId: '  ' }, { verifier: '' }, { verifier: { toString: 1 } },
    { canonicalAccountRefHash: 'a'.repeat(31) }, { isolationEvidenceHash: 'a'.repeat(129) },
    { isolationEvidenceHash: 'g'.repeat(32) }, { isolationAttested: 'true' },
    { verifiedAt: 'bad-date' }, { expiresAt: 'bad-date' }, { expiresAt: new Date(NOW).toISOString() },
    { verifiedAt: new Date(NOW - 30 * DAY - 1).toISOString() },
    { verifiedAt: new Date(NOW + 1).toISOString() },
  ];
  assert.equal(validate(null), false);
  assert.equal(validate([]), false);
  for (const fields of invalid) assert.equal(validate({ ...valid, ...fields }), false, JSON.stringify(fields));
});

test('status reads the process max age and compares JSON independent of key order', async t => {
  const entryOnDisk = dated(4, 99, 'fresh');
  const reordered = Object.fromEntries(Object.entries(entryOnDisk).reverse());
  const f = await fixture(t, { attestations: { [RID]: entryOnDisk }, running: { [RID]: reordered }, maxAge: 5 * DAY });
  const { code, output } = await f.invoke('status', '--days', '1');
  assert.equal(code, 0);
  assert.equal(output.loaded, true);
  assert.equal(output.items[0].state, 'expiring');
  assert.equal(output.items[0].daysLeft, 1);

  for (const maxAge of ['', ' \t', 'NaN', 'Infinity', 0, -5, 999]) {
    const bad = await fixture(t, { attestations: { [RID]: entryOnDisk }, maxAge });
    const result = await bad.invoke('status');
    assert.equal(result.code, 0);
    assert.equal(result.output.maxAgeMs, 30 * DAY);
    assert.equal(result.output.items[0].state, 'ok');
  }
  const boundary = await fixture(t, { attestations: { [RID]: dated(1_000 / DAY, 99, 'fresh') }, maxAge: ' 1e3 ' });
  const exact = await boundary.invoke('status');
  assert.equal(exact.output.maxAgeMs, 1000);
  assert.equal(exact.output.items[0].state, 'expiring');
  assert.equal(exact.output.items[0].daysLeft, 0);
  boundary.clock.now++;
  assert.equal((await boundary.invoke('status')).output.items[0].state, 'expired');
});

const arg = (args, key) => args[args.indexOf(key) + 1];

test('alerts deduplicate across runs and repeat expired and not_loaded alerts after three days', async t => {
  const expiring = 'local:admin:expiring';
  const missing = 'local:admin:missing';
  const unloaded = 'local:admin:unloaded';
  const entries = {
    [RID]: dated(31, 99, 'expired'), [expiring]: dated(23, 99, 'expiring', expiring),
    [unloaded]: dated(2, 22, 'unloaded', unloaded),
  };
  const f = await fixture(t, {
    attestations: entries, running: { ...entries, [unloaded]: dated(3, 21, 'previous', unloaded) },
    bindings: [binding(), binding(missing)],
  });
  assert.equal((await f.invoke('status', '--alert')).code, 0);
  assert.deepEqual(f.notifications.map(args => [arg(args, '--key'), arg(args, '--severity')]), [
    [`desk-attest:${SLUG}`, 'crit'], ['desk-attest:expiring', 'warn'], ['desk-attest:unloaded', 'warn'],
    ['desk-attest:missing', 'crit'],
  ]);
  assert.match(arg(f.notifications[0], '--action'), /check example-desk.*renew example-desk.*restart orkestr-ui/);
  assert.match(arg(f.notifications[2], '--action'), /^Run sudo systemctl restart orkestr-ui/);
  await f.invoke('status', '--alert');
  assert.equal(f.notifications.length, 4);
  f.clock.now += 3 * DAY - 1;
  await f.invoke('status', '--alert');
  assert.equal(f.notifications.length, 4);
  f.clock.now++;
  await f.invoke('status', '--alert');
  assert.equal(f.notifications.length, 6);
  assert.equal(arg(f.notifications[4], '--key'), `desk-attest:${SLUG}`);
  assert.equal(arg(f.notifications[5], '--key'), 'desk-attest:unloaded');
});

test('status reports critical running failures despite a healthy file and dedupes on both IDs', async t => {
  const disk = dated(1, 25, 'file-id');
  for (const [live, expected] of [
    [{ ...disk, attestationId: 'running-id', isolationAttested: false }, 'invalid'],
    [dated(1, -1, 'running-id'), 'expired'],
    [undefined, 'missing'],
  ]) {
    const f = await fixture(t, {
      attestations: { [RID]: disk }, running: live ? { [RID]: live } : {},
    });
    const first = await f.invoke('status', '--alert');
    const row = first.output.items[0];
    assert.equal(first.code, 0);
    assert.equal(row.file.state, 'ok');
    assert.equal(row.running.state, expected);
    assert.equal(row.state, expected);
    assert.equal(arg(f.notifications[0], '--severity'), 'crit');
    assert.equal(arg(f.notifications[0], '--action'),
      'Run sudo systemctl restart orkestr-ui when no V1 run or MCP call is in flight.');
    await f.invoke('status', '--alert');
    assert.equal(f.notifications.length, 1);
    await fs.writeFile(f.envFile, envText({ [RID]: { ...disk, attestationId: 'new-file-id' } }));
    await f.invoke('status', '--alert');
    assert.equal(f.notifications.length, 2);
    if (live) {
      const readFile = f.deps.readFile;
      f.deps.readFile = (file, ...args) => file === '/proc/50/environ'
        ? argv(`${ATTESTATIONS}=${JSON.stringify({ [RID]: { ...live, attestationId: 'new-running-id' } })}`)
        : readFile(file, ...args);
      await f.invoke('status', '--alert');
      assert.equal(f.notifications.length, 3);
    }
  }
});

test('status reports malformed running configuration and prioritizes not_loaded over expiring', async t => {
  const disk = dated(1, 25, 'file-id');
  for (const [raw, state] of [['{bad-json', 'invalid'], ['[]', 'invalid'], ['  ', 'missing']]) {
    const f = await fixture(t, {
      attestations: { [RID]: disk }, procFiles: { '/proc/50/environ': argv(`${ATTESTATIONS}=${raw}`, 'OTHER=private') },
    });
    const result = await f.invoke('status', '--alert');
    assert.equal(result.code, 0);
    assert.equal(result.output.items[0].running.state, state);
    assert.equal(result.output.items[0].state, state);
    assert.equal(arg(f.notifications[0], '--severity'), 'crit');
    assert.ok(!JSON.stringify(result).includes('private'));
  }
  const f = await fixture(t, {
    attestations: { [RID]: disk }, running: { [RID]: dated(25, 4, 'different-id') },
  });
  const result = await f.invoke('status');
  assert.equal(result.output.items[0].running.state, 'expiring');
  assert.equal(result.output.items[0].state, 'not_loaded');
});

test('unavailable orkestr-ui gets one service warning and no per-desk not_loaded warning', async t => {
  const attestations = { [RID]: dated(1, 25, 'first'), [OTHER]: dated(1, 25, 'second', OTHER) };
  for (const value of ['0\n', 'invalid\n', null, '51\n']) {
    const f = await fixture(t, { attestations, properties: { 'orkestr-ui.service/MainPID': value } });
    const exec = f.deps.exec;
    let mainPid = value;
    f.deps.exec = async (...args) => {
      if (args[1].includes('MainPID')) {
        if (mainPid === null) throw new Error('test MainPID read failure');
        return mainPid;
      }
      return exec(...args);
    };
    const result = await f.invoke('status', '--alert');
    assert.equal(result.code, 0);
    assert.equal(result.output.uiRunning, false);
    assert.equal(result.output.loadState, 'unavailable');
    assert.deepEqual(result.output.items.map(row => [row.state, row.running, row.loadState]), [
      ['ok', null, undefined], ['ok', null, undefined],
    ]);
    assert.deepEqual(f.notifications.map(args => [arg(args, '--key'), arg(args, '--severity')]), [
      ['desk-attest:orkestr-ui-not-running', 'warn'],
    ]);
    await f.invoke('status', '--alert');
    assert.equal(f.notifications.length, 1);
    mainPid = '50\n';
    await f.invoke('status', '--alert');
    mainPid = '0\n';
    await f.invoke('status', '--alert');
    assert.equal(f.notifications.length, 2);
  }
});

test('malformed bindings and resource IDs produce deduped critical items beside healthy desks', async t => {
  const badResource = 'other-boundary:admin:bad';
  const f = await fixture(t, {
    attestations: { [RID]: dated(1, 25, 'healthy'), [OTHER]: dated(1, 25, 'other', OTHER), [badResource]: null },
    bindings: [binding(), null, {}, { resourceId: 55, threadId: THREAD }, { resourceId: OTHER, threadId: 42 }],
  });
  const result = await f.invoke('status', '--alert');
  assert.equal(result.code, 0);
  assert.equal(result.output.items.find(row => row.slug === SLUG).state, 'ok');
  assert.equal(result.output.items.find(row => row.slug === 'other-desk').state, 'invalid');
  assert.equal(result.output.items.filter(row => row.state === 'invalid').length, 5);
  assert.equal(f.notifications.length, 5);
  assert.ok(f.notifications.every(args => arg(args, '--severity') === 'crit'));
  assert.ok(!JSON.stringify(result).includes(badResource));
  await f.invoke('status', '--alert');
  assert.equal(f.notifications.length, 5);
});

test('notify failure exits 1 and retries only the unsent alert', async t => {
  const missing = 'local:admin:missing';
  const f = await fixture(t, {
    bindings: [binding(), binding(missing)],
    notifyFails: args => arg(args, '--key') === `desk-attest:${SLUG}`,
  });
  const result = await f.invoke('status', '--alert');
  assert.equal(result.code, 1);
  assert.deepEqual(result.output.alertFailures, [{ slug: SLUG, state: 'expired' }]);
  assert.equal(f.notifications.length, 2);
  assert.equal((await f.invoke('status', '--alert')).code, 1);
  assert.equal(f.notifications.length, 3);
  assert.equal(arg(f.notifications[2], '--key'), `desk-attest:${SLUG}`);
});

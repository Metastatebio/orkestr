import { X509Certificate, createPrivateKey } from 'node:crypto';
import { constants } from 'node:fs';
import { access, lstat, open, readFile, stat } from 'node:fs/promises';
import { isAbsolute, normalize } from 'node:path';
import type { CoreIdentity } from './core-peer.mjs';
import type { ExistingProfile } from './provider.mjs';
import { record, wireId } from './wire.mjs';

export const LEAF_CONFIG_FORMAT = 'orkestr-whatsapp-leaf-v1';
export const LEAF_CONFIG_ENV = 'ORKESTR_WA_LEAF_CONFIG';

/** A refused launcher configuration. `field` and `reason` are safe to log. */
export class LeafConfigError extends Error {
  constructor(readonly field: string, readonly reason: string) {
    super('invalid_whatsapp_leaf_config');
  }
}

export interface LeafConfig {
  accountId: string;
  ownId: string;
  timeoutMs: number;
  core: CoreIdentity;
  profile: ExistingProfile;
  ackCorrelationDirectory: string;
  recovery: { stateDirectory: string; cutCursor: string | null; maxMessagesPerChat: number };
}

const fail = (field: string, reason: string): never => { throw new LeafConfigError(field, reason); };

function object(value: unknown, field: string, keys: readonly string[]) {
  if (!record(value)) return fail(field || 'config', 'object_required');
  for (const key of Object.keys(value)) {
    if (!keys.includes(key)) fail(`${field}${field && '.'}${/^[a-z0-9_]{1,64}$/.test(key) ? key : '?'}`, 'unknown_field');
  }
  for (const key of keys) if (!(key in value)) fail(`${field}${field && '.'}${key}`, 'missing_field');
  return value;
}

function absolute(value: unknown, field: string) {
  if (typeof value !== 'string' || !isAbsolute(value) || normalize(value) !== value || value.includes('\0')) {
    return fail(field, 'absolute_path_required');
  }
  return value;
}

function integer(value: unknown, field: string, min: number, max: number) {
  if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < min || value > max) {
    return fail(field, 'integer_out_of_range');
  }
  return value;
}

function matching(value: unknown, field: string, pattern: RegExp) {
  if (typeof value !== 'string' || !pattern.test(value)) return fail(field, 'invalid_value');
  return value;
}

/** Accepts 64 hex digits or 32 colon-separated pairs in either case. Returns Node's `fingerprint256` form. */
export function normalizeFingerprint(value: unknown, field = 'core.server_certificate_sha256') {
  if (typeof value !== 'string') return fail(field, 'sha256_fingerprint_required');
  const hex = /^[0-9a-fA-F]{64}$(?![\s\S])/.test(value) ? value
    : /^(?:[0-9a-fA-F]{2}:){31}[0-9a-fA-F]{2}$(?![\s\S])/.test(value) ? value.replaceAll(':', '') : undefined;
  if (!hex) return fail(field, 'sha256_fingerprint_required');
  return hex.toUpperCase().match(/../g)!.join(':');
}

async function ownerOnly(path: string, field: string, kind: 'directory' | 'file') {
  const info = await lstat(path).catch(() => fail(field, `${kind}_missing`));
  if (kind === 'directory' ? !info.isDirectory() : !info.isFile()) fail(field, `regular_${kind}_required`);
  if ((info.mode & 0o077) !== 0) fail(field, 'owner_only_permissions_required');
  if (info.uid !== process.getuid?.()) fail(field, 'process_owner_required');
}

async function certificate(path: string, field: string) {
  const info = await stat(path).catch(() => fail(field, 'file_missing'));
  if (!info.isFile()) fail(field, 'regular_file_required');
  const pem = await readFile(path).catch(() => fail(field, 'file_unreadable'));
  try {
    return { pem, certificate: new X509Certificate(pem) };
  } catch {
    return fail(field, 'invalid_certificate');
  }
}

// Opens without following links and checks the opened file, so the checked file is the one read.
async function privateKey(path: string, field: string) {
  await ownerOnly(path, field, 'file');
  const file = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW).catch(() => fail(field, 'file_unreadable'));
  try {
    const info = await file.stat();
    if (!info.isFile() || (info.mode & 0o077) !== 0 || info.uid !== process.getuid?.()) fail(field, 'owner_only_permissions_required');
    const pem = await file.readFile();
    try {
      return { pem, key: createPrivateKey(pem) };
    } catch {
      return fail(field, 'invalid_private_key');
    }
  } finally {
    await file.close();
  }
}

/** Checks an absolute path to a directory that only this process's user can open, and returns it. */
export async function ownerOnlyDirectory(path: string | undefined, field: string) {
  const directory = absolute(path, field);
  await ownerOnly(directory, field, 'directory');
  return directory;
}

/** Reads and validates the launcher configuration, then loads the TLS material it names. */
export async function loadLeafConfig(path: string | undefined): Promise<LeafConfig> {
  const configPath = absolute(path, LEAF_CONFIG_ENV);
  const text = await readFile(configPath, 'utf8').catch(() => fail(LEAF_CONFIG_ENV, 'file_unreadable'));
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    fail('config', 'invalid_json');
  }
  const config = object(parsed, '', ['format', 'account_id', 'own_id', 'timeout_ms', 'core', 'profile',
    'ack_correlation_directory', 'recovery']);
  if (config.format !== LEAF_CONFIG_FORMAT) fail('format', 'unsupported_format');
  const accountId = wireId(config.account_id) ? config.account_id : fail('account_id', 'invalid_value');
  const ownId = matching(config.own_id, 'own_id', /^[0-9]{1,32}@c\.us$(?![\s\S])/);
  const timeoutMs = integer(config.timeout_ms, 'timeout_ms', 1_000, 600_000);

  const core = object(config.core, 'core', ['socket', 'server_name', 'server_certificate_sha256',
    'ca_certificate', 'client_certificate', 'client_private_key']);
  const socketPath = absolute(core.socket, 'core.socket');
  const serverName = matching(core.server_name, 'core.server_name', /^[A-Za-z0-9](?:[A-Za-z0-9.-]{0,251}[A-Za-z0-9])?$(?![\s\S])/);
  const fingerprint256 = normalizeFingerprint(core.server_certificate_sha256);
  const caPath = absolute(core.ca_certificate, 'core.ca_certificate');
  const certPath = absolute(core.client_certificate, 'core.client_certificate');
  const keyPath = absolute(core.client_private_key, 'core.client_private_key');

  const profile = object(config.profile, 'profile', ['directory', 'client_id', 'chrome_executable']);
  const profileDirectory = absolute(profile.directory, 'profile.directory');
  const clientId = matching(profile.client_id, 'profile.client_id', /^[-_a-zA-Z0-9]{1,64}$(?![\s\S])/);
  const chromeExecutable = absolute(profile.chrome_executable, 'profile.chrome_executable');

  const ackCorrelationDirectory = absolute(config.ack_correlation_directory, 'ack_correlation_directory');
  const recovery = object(config.recovery, 'recovery', ['state_directory', 'cut_cursor', 'max_messages_per_chat']);
  const stateDirectory = absolute(recovery.state_directory, 'recovery.state_directory');
  const cutCursor = recovery.cut_cursor === null ? null : absolute(recovery.cut_cursor, 'recovery.cut_cursor');
  const maxMessagesPerChat = integer(recovery.max_messages_per_chat, 'recovery.max_messages_per_chat', 1, 500);

  // Files and directories are checked after the whole shape is valid.
  await ownerOnly(ackCorrelationDirectory, 'ack_correlation_directory', 'directory');
  await ownerOnly(stateDirectory, 'recovery.state_directory', 'directory');
  await access(chromeExecutable, constants.X_OK).catch(() => fail('profile.chrome_executable', 'executable_required'));
  const ca = await certificate(caPath, 'core.ca_certificate');
  const cert = await certificate(certPath, 'core.client_certificate');
  const key = await privateKey(keyPath, 'core.client_private_key');
  if (!cert.certificate.checkPrivateKey(key.key)) fail('core.client_private_key', 'certificate_key_mismatch');

  return {
    accountId, ownId, timeoutMs, ackCorrelationDirectory,
    core: { socketPath, serverName, fingerprint256, ca: ca.pem, cert: cert.pem, key: key.pem },
    profile: { directory: profileDirectory, clientId, chromeExecutable },
    recovery: { stateDirectory, cutCursor, maxMessagesPerChat },
  };
}

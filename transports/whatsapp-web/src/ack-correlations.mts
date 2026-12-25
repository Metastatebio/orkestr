import { randomUUID } from 'node:crypto';
import { link, lstat, open, readFile, readdir, unlink, writeFile } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { record, sequence, stableId, wireId } from './wire.mjs';

export type ProviderIdentity = { account_id: string; chat_id: string; provider_message_id: string };

export interface SendCorrelation {
  binding_id: string;
  send_id: string;
  attempt_id: string;
  dispatchEpoch: string;
}

export interface StoredCorrelation {
  identity: ProviderIdentity;
  correlation: SendCorrelation;
  ageMs: number;
  /** The epoch that already re-reported a server-accepted ACK, if any. */
  reportedEpoch: string | undefined;
}

const RECORD = /^[0-9a-f]{64}$(?![\s\S])/;
const REPORTED = '.reported';

function missing(error: unknown) {
  return record(error) && error.code === 'ENOENT';
}

export class AckCorrelations {
  private constructor(private readonly directory: string) {}

  static async open(directory: string) {
    if (!isAbsolute(directory)) throw new Error('invalid_ack_correlation_directory');
    const info = await lstat(directory);
    if (!info.isDirectory() || (info.mode & 0o077) !== 0) throw new Error('invalid_ack_correlation_directory');
    return new AckCorrelations(directory);
  }

  #path({ account_id, chat_id, provider_message_id }: ProviderIdentity) {
    return join(this.directory, stableId(account_id, chat_id, provider_message_id));
  }

  async #read(path: string): Promise<Record<string, unknown> | undefined> {
    let json: string;
    try {
      json = await readFile(path, 'utf8');
    } catch (error) {
      if (missing(error)) return;
      throw error;
    }
    const value: unknown = JSON.parse(json);
    if (!record(value) || !wireId(value.binding_id) || !wireId(value.send_id) ||
        !wireId(value.attempt_id) || !sequence(value.dispatchEpoch)) throw new Error('invalid_ack_correlation');
    return value;
  }

  async get(identity: ProviderIdentity): Promise<SendCorrelation | undefined> {
    const value = await this.#read(this.#path(identity));
    if (!value) return;
    const { binding_id, send_id, attempt_id, dispatchEpoch } = value as unknown as SendCorrelation;
    return { binding_id, send_id, attempt_id, dispatchEpoch };
  }

  async remember(identity: ProviderIdentity, correlation: SendCorrelation) {
    const temporary = join(this.directory, `.${randomUUID()}`);
    const file = await open(temporary, 'wx', 0o600);
    try {
      try {
        // The provider identity lets a later session re-report the current ACK.
        await file.writeFile(JSON.stringify({ ...correlation, ...identity }));
        await file.sync();
      } finally {
        await file.close();
      }
      // Publish a complete record without replacing a provider ID's existing attempt.
      try {
        await link(temporary, this.#path(identity));
      } catch (error) {
        if (!record(error) || error.code !== 'EEXIST') throw error;
        if (!isDeepStrictEqual(await this.get(identity), correlation)) throw new Error('ack_correlation_conflict');
      }
    } finally {
      await unlink(temporary);
    }
    await this.#syncDirectory();
  }

  async #syncDirectory() {
    const directory = await open(this.directory, 'r');
    try {
      await directory.sync();
    } finally {
      await directory.close();
    }
  }

  /** Stored correlations with their provider identity and age. Records without an identity are listed for pruning only. */
  async list(): Promise<(StoredCorrelation | { identity: undefined; path: string; ageMs: number })[]> {
    const now = Date.now();
    const found = [];
    for (const name of await readdir(this.directory)) {
      if (!RECORD.test(name)) continue;
      const path = join(this.directory, name);
      const [value, info] = await Promise.all([this.#read(path).catch(() => undefined), lstat(path).catch(() => undefined)]);
      if (!value || !info?.isFile()) continue;
      const ageMs = now - info.mtimeMs;
      const { account_id, chat_id, provider_message_id } = value;
      if (!wireId(account_id) || !wireId(chat_id) || !wireId(provider_message_id) ||
          stableId(account_id, chat_id, provider_message_id) !== name) {
        found.push({ identity: undefined, path, ageMs });
        continue;
      }
      const reported = await readFile(path + REPORTED, 'utf8').catch(() => undefined);
      const { binding_id, send_id, attempt_id, dispatchEpoch } = value as unknown as SendCorrelation;
      found.push({
        identity: { account_id, chat_id, provider_message_id }, correlation: { binding_id, send_id, attempt_id, dispatchEpoch },
        ageMs, reportedEpoch: sequence(reported) ? reported : undefined,
      });
    }
    return found;
  }

  /** Records that this epoch re-reported a server-accepted ACK for the identity. */
  async markReported(identity: ProviderIdentity, epoch: string) {
    await writeFile(this.#path(identity) + REPORTED, epoch, { mode: 0o600 });
  }

  async forget(target: ProviderIdentity | string) {
    const path = typeof target === 'string' ? target : this.#path(target);
    for (const file of [path, path + REPORTED]) {
      await unlink(file).catch(error => { if (!missing(error)) throw error; });
    }
    await this.#syncDirectory();
  }
}

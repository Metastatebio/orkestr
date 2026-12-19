import { randomUUID } from 'node:crypto';
import { link, lstat, open, readFile, unlink } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { record, sequence, stableId, wireId } from './wire.mjs';

type ProviderIdentity = { account_id: string; chat_id: string; provider_message_id: string };

export interface SendCorrelation {
  binding_id: string;
  send_id: string;
  attempt_id: string;
  dispatchEpoch: string;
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

  async get(identity: ProviderIdentity): Promise<SendCorrelation | undefined> {
    let json: string;
    try {
      json = await readFile(this.#path(identity), 'utf8');
    } catch (error) {
      if (record(error) && error.code === 'ENOENT') return;
      throw error;
    }
    const value: unknown = JSON.parse(json);
    if (!record(value) || !wireId(value.binding_id) || !wireId(value.send_id) ||
        !wireId(value.attempt_id) || !sequence(value.dispatchEpoch)) throw new Error('invalid_ack_correlation');
    const { binding_id, send_id, attempt_id, dispatchEpoch } = value;
    return { binding_id, send_id, attempt_id, dispatchEpoch };
  }

  async remember(identity: ProviderIdentity, correlation: SendCorrelation) {
    const temporary = join(this.directory, `.${randomUUID()}`);
    const file = await open(temporary, 'wx', 0o600);
    try {
      try {
        await file.writeFile(JSON.stringify(correlation));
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
    const directory = await open(this.directory, 'r');
    try {
      await directory.sync();
    } finally {
      await directory.close();
    }
  }
}

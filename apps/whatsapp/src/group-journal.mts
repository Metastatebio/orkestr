import { randomUUID } from 'node:crypto';
import { link, lstat, mkdir, open, readdir, readFile, rename, unlink } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import type { GroupMember } from '../../../checks/tests/contracts/whatsapp/v1/group-bindings.mjs';
import { record, stableId, wireId } from './wire.mjs';

export const GROUP_JOURNAL_FORMAT = 'orkestr-whatsapp-group-journal-v1';
/** The journal's subdirectory of the recovery state directory. */
export const GROUP_JOURNAL_DIRECTORY = 'group-journal';

/** Optional group setup after creation. Failures are kept here and never retried as a create. */
export interface GroupSetup {
  admins: boolean;
  open: boolean;
}

/**
 * One `create_group` request. `creating` is written before the provider is
 * called. `created` carries the group's chat ID and the members reported for it.
 */
export interface GroupRecord {
  account_id: string;
  request_id: string;
  /** SHA-256 of `[title, sorted participants, sorted admins]`. */
  material: string;
  admins: string[];
  state: 'creating' | 'created';
  started_at_ms: number;
  chat_id: string | null;
  members: GroupMember[] | null;
  setup: GroupSetup | null;
}

const KEYS = ['format', 'account_id', 'request_id', 'material', 'admins', 'state', 'started_at_ms', 'chat_id', 'members', 'setup'];

function parse(text: string): GroupRecord {
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    throw new Error('invalid_group_journal_record');
  }
  if (!record(value) || Object.keys(value).length !== KEYS.length || !KEYS.every(key => key in value) ||
      value.format !== GROUP_JOURNAL_FORMAT || !wireId(value.account_id) || !wireId(value.request_id) ||
      typeof value.material !== 'string' || !/^[0-9a-f]{64}$/.test(value.material) ||
      !Array.isArray(value.admins) || !value.admins.every(wireId) ||
      (value.state !== 'creating' && value.state !== 'created') ||
      typeof value.started_at_ms !== 'number' || !Number.isSafeInteger(value.started_at_ms) || value.started_at_ms < 0 ||
      !(value.chat_id === null || wireId(value.chat_id)) || (value.state === 'created') !== (value.chat_id !== null) ||
      !(value.members === null || (Array.isArray(value.members) && value.members.every(member =>
        record(member) && Object.keys(member).length === 2 && wireId(member.participant_id) && typeof member.admin === 'boolean'))) ||
      !(value.setup === null || (record(value.setup) && Object.keys(value.setup).length === 2 &&
        typeof value.setup.admins === 'boolean' && typeof value.setup.open === 'boolean'))) {
    throw new Error('invalid_group_journal_record');
  }
  const { format: _, ...rest } = value;
  return rest as unknown as GroupRecord;
}

/**
 * Durable per-request records for `create_group`, one file per account and
 * request ID in an owner-only directory. Each write goes to a temporary file
 * that is synced, then linked or renamed into place, and the directory is
 * synced before the write resolves.
 */
export class GroupJournal {
  private constructor(readonly directory: string) {}

  /** Opens the journal, creating the directory with mode 0700 when it is missing. */
  static async open(directory: string) {
    if (!isAbsolute(directory)) throw new Error('invalid_group_journal_directory');
    await mkdir(directory, { mode: 0o700 }).catch((error: unknown) => {
      if (!record(error) || error.code !== 'EEXIST') throw error;
    });
    const info = await lstat(directory);
    if (!info.isDirectory() || (info.mode & 0o077) !== 0 || info.uid !== process.getuid?.()) {
      throw new Error('invalid_group_journal_directory');
    }
    return new GroupJournal(directory);
  }

  #name(accountId: string, requestId: string) {
    return stableId(accountId, requestId);
  }

  async get(accountId: string, requestId: string): Promise<GroupRecord | undefined> {
    let text: string;
    try {
      text = await readFile(join(this.directory, this.#name(accountId, requestId)), 'utf8');
    } catch (error) {
      if (record(error) && error.code === 'ENOENT') return;
      throw error;
    }
    const entry = parse(text);
    if (entry.account_id !== accountId || entry.request_id !== requestId) throw new Error('invalid_group_journal_record');
    return entry;
  }

  /** Whether a request other than this one recorded `chatId`. */
  async recordedElsewhere(chatId: string, accountId: string, requestId: string) {
    const own = this.#name(accountId, requestId);
    for (const name of await readdir(this.directory)) {
      if (name === own || !/^[0-9a-f]{64}$/.test(name)) continue;
      const entry = parse(await readFile(join(this.directory, name), 'utf8'));
      if (entry.chat_id === chatId) return true;
    }
    return false;
  }

  /** Writes a new record. Refuses to replace an existing one. */
  async begin(entry: GroupRecord) {
    await this.#write(entry, 'link');
  }

  /** Replaces the request's record. */
  async update(entry: GroupRecord) {
    await this.#write(entry, 'rename');
  }

  async remove(accountId: string, requestId: string) {
    await unlink(join(this.directory, this.#name(accountId, requestId)));
    await this.#syncDirectory();
  }

  async #write(entry: GroupRecord, publish: 'link' | 'rename') {
    const target = join(this.directory, this.#name(entry.account_id, entry.request_id));
    const temporary = join(this.directory, `.${randomUUID()}`);
    const file = await open(temporary, 'wx', 0o600);
    try {
      try {
        await file.writeFile(JSON.stringify({ format: GROUP_JOURNAL_FORMAT, ...entry }));
        await file.sync();
      } finally {
        await file.close();
      }
      if (publish === 'link') {
        try {
          await link(temporary, target);
        } catch (error) {
          if (record(error) && error.code === 'EEXIST') throw new Error('group_journal_conflict');
          throw error;
        }
        await unlink(temporary);
      } else {
        await rename(temporary, target);
      }
    } catch (error) {
      await unlink(temporary).catch(() => {});
      throw error;
    }
    await this.#syncDirectory();
  }

  async #syncDirectory() {
    const handle = await open(this.directory, 'r');
    try {
      await handle.sync();
    } finally {
      await handle.close();
    }
  }
}

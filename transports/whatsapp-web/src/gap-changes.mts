import { randomUUID } from 'node:crypto';
import { open, rename, unlink } from 'node:fs/promises';
import { join } from 'node:path';
import type { ProviderMessage } from './provider.mjs';

export const GAP_CHANGES_FORMAT = 'orkestr-whatsapp-gap-changes-v1';

/**
 * A provider change that the replay cannot deliver to Core:
 * `edited` changes a message at or before the cursor, `deleted` revokes a
 * message from the cursor's `recent_ids`, and `edited_before_replay` marks a
 * replayed message whose original text is gone.
 */
export interface GapChange {
  provider_message_id: string;
  kind: 'edited' | 'deleted' | 'edited_before_replay';
  from_me: boolean;
  sent_at_ms: number;
  edited_at_ms?: number;
}

export interface GapChangeCounts {
  chats: number;
  edited: number;
  deleted: number;
  editedBeforeReplay: number;
}

/** The sender's last edit time in milliseconds, as whatsapp-web.js reports it. */
export function editTime(message: ProviderMessage) {
  const time = message.latestEditSenderTimestampMs;
  return typeof time === 'number' && Number.isSafeInteger(time) && time > 0 ? time : undefined;
}

export function countChanges(changes: ReadonlyMap<string, readonly GapChange[]>): GapChangeCounts {
  const counts = { chats: 0, edited: 0, deleted: 0, editedBeforeReplay: 0 };
  for (const list of changes.values()) {
    if (list.length) counts.chats += 1;
    for (const { kind } of list) {
      if (kind === 'edited') counts.edited += 1;
      else if (kind === 'deleted') counts.deleted += 1;
      else counts.editedBeforeReplay += 1;
    }
  }
  return counts;
}

/** Writes `body` to `directory/name` through a synced temporary file with mode 0600. */
export async function writePrivateFile(directory: string, name: string, body: string) {
  const temporary = join(directory, `.${name}.${randomUUID()}`);
  const file = await open(temporary, 'wx', 0o600);
  try {
    try {
      await file.writeFile(body);
      await file.sync();
    } finally {
      await file.close();
    }
    await rename(temporary, join(directory, name));
  } catch (error) {
    await unlink(temporary).catch(() => {});
    throw error;
  }
  const handle = await open(directory, 'r');
  try {
    await handle.sync();
  } finally {
    await handle.close();
  }
}

/** Stores one pass's changes for operator reconciliation. Core never receives them. */
export function writeGapReport(directory: string, accountId: string, epoch: string, changes: ReadonlyMap<string, readonly GapChange[]>) {
  const chats = Object.fromEntries([...changes].filter(([, list]) => list.length).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
  const body = JSON.stringify({ format: GAP_CHANGES_FORMAT, account_id: accountId, session_epoch: epoch, chats });
  return writePrivateFile(directory, `gap-changes-${epoch}.json`, body);
}

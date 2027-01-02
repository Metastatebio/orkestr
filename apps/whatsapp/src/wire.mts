import { createHash } from 'node:crypto';
import Ajv2020 from 'ajv/dist/2020.js';
import schema from '../../../crates/contracts/schema/whatsapp-transport-v1.json' with { type: 'json' };
import groupSchema from '../../../crates/contracts/schema/whatsapp-group-v1.json' with { type: 'json' };
import type { EnvelopeV1, Scope } from '../../../checks/tests/contracts/whatsapp/v1/bindings.mjs';
import type { GroupEnvelopeV1, GroupEnvelopeV1GroupCommand } from '../../../checks/tests/contracts/whatsapp/v1/group-bindings.mjs';

// Limits on the local framing. Core can grant smaller per-media limits.
export const MAX_CONTROL_BYTES = 256 * 1024;
export const MAX_MEDIA_BYTES = 64 * 1024 * 1024;
const ajv = new Ajv2020.default()
  .addFormat('uint8', { type: 'number', validate: value => Number.isInteger(value) && value >= 0 && value <= 255 });
export const validateEnvelope = ajv.compile<EnvelopeV1>(schema);
export const validateGroupEnvelope = ajv.compile<GroupEnvelopeV1>(groupSchema);

export const MAX_GROUP_TITLE_CHARS = 100;
export const MAX_GROUP_PARTICIPANTS = 16;
export const MAX_GROUP_PICTURE_CHARS = 200 * 1024;

/** 1 to 100 characters, no control characters and no leading or trailing whitespace. */
export function validGroupTitle(title: string) {
  const length = [...title].length;
  return length >= 1 && length <= MAX_GROUP_TITLE_CHARS && !/^\p{White_Space}|\p{White_Space}$|\p{Cc}/u.test(title);
}

/** A `group_command` frame that matches the schema and the command rules Core writes by. */
export function groupCommand(value: unknown): value is GroupEnvelopeV1GroupCommand {
  if (!validateGroupEnvelope(value) || value.kind !== 'group_command') return false;
  const { command } = value;
  if (command.type === 'group_metadata') return true;
  if (command.type !== 'create_group') {
    return command.chat_id.endsWith('@g.us') && (command.type === 'set_group_subject' ? validGroupTitle(command.title)
      : command.data.length <= MAX_GROUP_PICTURE_CHARS && /^[A-Za-z0-9+/=]+$(?![\s\S])/.test(command.data));
  }
  const participants = new Set(command.participants);
  return validGroupTitle(command.title) && participants.size === command.participants.length &&
    command.participants.every(id => /^[0-9]{5,24}@(c\.us|lid|s\.whatsapp\.net)$(?![\s\S])/.test(id)) &&
    participants.size >= 1 && participants.size <= MAX_GROUP_PARTICIPANTS &&
    new Set(command.admins).size === command.admins.length && command.admins.every(id => participants.has(id));
}

export function record(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

export function wireId(value: unknown): value is string {
  return typeof value === 'string' && /^[!-~]{1,256}$(?![\s\S])/.test(value);
}

export function sequence(value: unknown): value is string {
  return typeof value === 'string' && /^[1-9][0-9]{0,18}$(?![\s\S])/.test(value);
}

export function sameChat(scope: Scope, chat: { account_id: string; chat_id: string; chat_kind: string }) {
  return scope.account_id === chat.account_id && scope.chat_id === chat.chat_id && scope.chat_kind === chat.chat_kind;
}

export function sha256(data: Buffer | string) {
  return createHash('sha256').update(data).digest('hex');
}

export function stableId(...parts: string[]) {
  return sha256(JSON.stringify(parts));
}

/** Runs `operation` until it settles, the session ends or the deadline passes. The operation itself is not cancelled. */
export function timed<T>(operation: () => Promise<T>, session: AbortSignal, timeoutMs: number): Promise<T> {
  const signal = AbortSignal.any([session, AbortSignal.timeout(timeoutMs)]);
  return new Promise((resolve, reject) => {
    signal.throwIfAborted();
    const abort = () => reject(signal.reason);
    signal.addEventListener('abort', abort, { once: true });
    void Promise.resolve().then(() => {
      signal.throwIfAborted();
      return operation();
    }).then(resolve, reject).finally(() => signal.removeEventListener('abort', abort));
  });
}

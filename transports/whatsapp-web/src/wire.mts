import { createHash } from 'node:crypto';
import Ajv2020 from 'ajv/dist/2020.js';
import schema from '../../../crates/contracts/schema/whatsapp-transport-v1.json' with { type: 'json' };
import type { EnvelopeV1, Scope } from '../../../tests/contracts/whatsapp/v1/bindings.mjs';

// Limits on the local framing. Core can grant smaller per-media limits.
export const MAX_CONTROL_BYTES = 256 * 1024;
export const MAX_MEDIA_BYTES = 64 * 1024 * 1024;
export const validateEnvelope = new Ajv2020.default()
  .addFormat('uint8', { type: 'number', validate: value => Number.isInteger(value) && value >= 0 && value <= 255 })
  .compile<EnvelopeV1>(schema);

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

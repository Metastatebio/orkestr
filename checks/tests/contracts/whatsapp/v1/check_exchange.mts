import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import type { EnvelopeV1 } from "./bindings.mts";
import type { GroupCommand, GroupEnvelopeV1, GroupResult } from "./group-bindings.mts";

type Schema = {
  $ref?: string;
  type?: string;
  const?: unknown;
  enum?: unknown[];
  pattern?: string;
  oneOf?: Schema[];
  anyOf?: Schema[];
  required?: string[];
  properties?: Record<string, Schema>;
  items?: Schema;
  additionalProperties?: boolean;
};

const load = (path: string) => JSON.parse(readFileSync(new URL(path, import.meta.url), "utf8"));
const schema: Schema & { $defs: Record<string, Schema> } =
  load("../../../../../crates/contracts/schema/whatsapp-transport-v1.json");

function matches(rule: Schema, wire: unknown, defs = schema.$defs): boolean {
  if (rule.$ref) return matches(defs[rule.$ref.replace("#/$defs/", "")], wire, defs);
  if (rule.oneOf) return rule.oneOf.filter(choice => matches(choice, wire, defs)).length === 1;
  if (rule.anyOf) return rule.anyOf.some(choice => matches(choice, wire, defs));
  if ("const" in rule) return wire === rule.const;
  if (rule.enum) return rule.enum.includes(wire);
  switch (rule.type) {
    case "object": {
      if (wire === null || typeof wire !== "object" || Array.isArray(wire)) return false;
      const fields = wire as Record<string, unknown>;
      return rule.required!.every(key => Object.hasOwn(fields, key))
        && Object.entries(fields).every(([key, value]) =>
          Object.hasOwn(rule.properties!, key)
          ? matches(rule.properties![key], value, defs)
          : rule.additionalProperties !== false);
    }
    case "array":
      return Array.isArray(wire) && wire.every(entry => matches(rule.items!, entry, defs));
    case "string":
      return typeof wire === "string" && (!rule.pattern || new RegExp(rule.pattern).test(wire));
    case "boolean":
      return typeof wire === "boolean";
    case "null":
      return wire === null;
    default:
      throw new Error(`Fixture checker has no rule for ${rule.type}`);
  }
}

function decode(wire: unknown): EnvelopeV1 {
  assert(matches(schema, wire));
  return wire as EnvelopeV1;
}

const rows: EnvelopeV1[] = load("./exchange.json").map(decode);
const [ready, inbound, replay, edit, send, receipt, failure] = rows;
assert(ready.kind === "session" && inbound.kind === "inbound_event" && inbound.change.type === "message");
assert(edit.kind === "inbound_event" && edit.change.type === "edit");
assert(send.kind === "send" && send.action.type === "message");
assert(receipt.kind === "receipt" && receipt.result.state === "accepted");
assert(failure.kind === "failure" && failure.failed.operation === "send");
assert.equal(inbound.session_epoch, ready.session_epoch);
assert.deepEqual(inbound, replay);
assert.notEqual(inbound.event_id, edit.event_id);
assert.equal(inbound.provider_message_id, edit.provider_message_id);
assert.equal(BigInt(edit.sequence) - BigInt(inbound.sequence), 1n);
assert.equal(send.send_id, receipt.send_id);
assert.equal(send.attempt_id, receipt.attempt_id);
assert.equal(send.action.quoted_provider_message_id, inbound.provider_message_id);
assert.equal(Buffer.from(send.action.text).toString("hex"), "5265706c790a0a4772c3bcc39f6520f09f938e0a");
assert.deepEqual(send.action.attachment, inbound.change.attachments[0]);
assert.equal(failure.failed.dispatch, "unknown");

const legacy = load("./legacy-observation.json");
assert.equal(inbound.provider_message_id, legacy.journal.id);
assert.notEqual(inbound.provider_message_id, legacy.adapter_input.publicMessageId);
for (const [index, attachment] of inbound.change.attachments.entries()) {
  const binary = Buffer.from(legacy.media[index].fixture_hex, "hex");
  assert.equal(attachment.attachment_id, legacy.media[index].id);
  assert.equal(attachment.sha256, createHash("sha256").update(binary).digest("hex"));
  assert.equal(attachment.size_bytes, String(binary.length));
}

for (const row of rows) assert.throws(() => decode({ ...row, schema_version: 2 }));
assert.throws(() => decode({ ...inbound, sequence: Number(inbound.sequence) }));
assert.throws(() => decode({ ...inbound, sequence: "01" }));
assert.throws(() => decode({ ...inbound, scope: { ...inbound.scope, extra: true } }));
assert.throws(() => decode({
  ...inbound,
  change: { ...inbound.change, attachments: [{ ...inbound.change.attachments[0], sha256: "invalid" }] },
}));

for (const [name, wire] of Object.entries<Record<string, unknown>>(load("./unknown-fields.json"))) {
  const { unexpected, ...valid } = wire;
  assert.equal(unexpected, true);
  assert(matches(schema.$defs[name], valid), name);
  assert(!matches(schema.$defs[name], wire), name);
}

// Group commands: one result per command ID, and a retried request keeps its group.
const groupSchema: Schema & { $defs: Record<string, Schema> } =
  load("../../../../../crates/contracts/schema/whatsapp-group-v1.json");
function decodeGroup(wire: unknown): GroupEnvelopeV1 {
  assert(matches(groupSchema, wire, groupSchema.$defs));
  return wire as GroupEnvelopeV1;
}
const groupRows: GroupEnvelopeV1[] = load("./group-exchange.json").map(decodeGroup);
const commands = new Map<string, GroupCommand>();
const results = new Map<string, GroupResult>();
for (const row of groupRows) {
  if (row.kind === "group_command") commands.set(row.command_id, row.command);
  else results.set(row.command_id, row.result);
}
assert.deepEqual([...results.keys()].sort(), [...commands.keys()].sort());
const groups = new Map<string, string>();
for (const [id, command] of commands) {
  const result = results.get(id)!;
  if (command.type === "create_group" && result.state === "created") {
    assert.equal(result.request_id, command.request_id);
    assert.equal(groups.get(command.request_id) ?? result.chat_id, result.chat_id);
    groups.set(command.request_id, result.chat_id);
  }
}
assert.deepEqual([...results.values()].flatMap(r => r.state === "created" ? [r.source] : []), ["provider", "journal"]);
for (const row of groupRows) assert.throws(() => decodeGroup({ ...row, schema_version: 2 }));
const [create] = groupRows;
assert(create.kind === "group_command" && create.command.type === "create_group");
assert.throws(() => decodeGroup({ ...create, command: { ...create.command, unexpected: true } }));
assert.throws(() => decodeGroup({ ...create, command: { type: "set_group_picture", chat_id: "1-2@g.us" } }));

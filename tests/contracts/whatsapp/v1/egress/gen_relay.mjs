// Differential fixture for core/server/src/whatsapp/egress/relay.rs.
//
// Runs the pinned V1 scoped relay text stage (whatsapp-scoped-group-formatting.js
// and the pseudo-timer text join of whatsapp-scoped-remote-timer-replies.js) on
// synthetic cases and records its output in relay.json. Long texts are stored as
// seed rules ({"repeat": spec, "times": n}) that the Rust test expands the same
// way; outputs longer than 2000 code units are stored as SHA-256, length and ends.
//
//   node gen_relay.mjs <legacy connectors dir> [--check]
//
// --check regenerates in memory and fails on any byte difference.
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { readFile, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const args = process.argv.slice(2);
const check = args.includes('--check');
const [legacyRoot] = args.filter(arg => arg !== '--check');
assert(legacyRoot, 'usage: node gen_relay.mjs <legacy connectors dir> [--check]');
const source = name => resolve(legacyRoot, 'packages/connectors/src', name);
const relay = await import(pathToFileURL(source('whatsapp-scoped-group-formatting.js')));

// The formatter's footer strip: the real export when whatsapp-formatting.js
// imports in this checkout, else its pinned pattern and function source alone
// (the module's core/storage imports are not part of every checkout).
let stripWhatsAppDebugFooter;
let stripOrigin = 'import';
try {
  ({ stripWhatsAppDebugFooter } = await import(pathToFileURL(source('whatsapp-formatting.js'))));
} catch {
  const text = await readFile(source('whatsapp-formatting.js'), 'utf8');
  const pattern = text.match(/^const WHATSAPP_DEBUG_FOOTER_PATTERN = .*;$/m)?.[0];
  const body = text.match(/^export function stripWhatsAppDebugFooter\(text\) \{\n[\s\S]*?\n\}$/m)?.[0];
  assert(pattern && body, 'stripWhatsAppDebugFooter source not found');
  stripWhatsAppDebugFooter = new Function(`${pattern}\n${body.replace(/^export /, '')}\nreturn stripWhatsAppDebugFooter;`)();
  stripOrigin = 'pinned source text';
}

// The pseudo-timer text join is inline in the remote timer loop; pin its lines.
const remote = await readFile(source('whatsapp-scoped-remote-timer-replies.js'), 'utf8');
for (const line of [
  "label: String(parent.text || '').replace(/^Scheduled timer:\\s*/, ''), timerId: parent.timerId, postAuthor: parent.postAuthor",
  'const header = scopedReplyHeader(label);',
  'text: header ? `${header}\\n${answer.text}` : answer.text',
  'deliveryType: scopedReplyDeliveryType(label)',
]) assert(remote.includes(line), `remote timer text join changed: ${line}`);
const timerLabel = parentText => String(parentText || '').replace(/^Scheduled timer:\s*/, '');
const timerText = (header, answerText) => (header ? `${header}\n${answerText}` : answerText);

const expand = spec => (typeof spec === 'string' ? spec
  : Array.isArray(spec) ? spec.map(expand).join('') : expand(spec.repeat).repeat(spec.times));
const rep = (repeat, times) => ({ repeat, times });
// `n` five-letter words separated by spaces: exactly 5n code units.
const para = n => [rep('word ', n - 1), 'words'];

let lossy = false;
const sha256 = text => crypto.createHash('sha256').update(text).digest('hex');
function enc(value) {
  const text = value.toWellFormed();
  if (text !== value) lossy = true;
  if (text.length <= 2000) return text;
  const points = Array.from(text);
  return { sha256: sha256(text), len: text.length, head: points.slice(0, 40).join(''), tail: points.slice(-40).join('') };
}
const encEntry = entry => (typeof entry === 'string' ? enc(entry)
  : { document: { filename: entry.document.filename, mimetype: entry.document.mimetype, text: enc(entry.document.text) } });

function runChunks(c, text, deliveryType, needsYouText) {
  const footer = c.footer === null ? null : expand(c.footer);
  assert(c.formatter || footer === null, `${c.name}: a footer needs a formatter`);
  const config = { replyPrefix: expand(c.replyPrefix), ...(c.maxReplyChars === null ? {} : { maxReplyChars: c.maxReplyChars }) };
  const env = c.env === null ? {} : { ORKESTR_WHATSAPP_MAX_REPLY_CHARS: c.env };
  const formatter = c.formatter ? {
    stripWhatsAppDebugFooter,
    shouldAppendWhatsAppDebugFooter: () => footer !== null,
    whatsappDebugFooter: () => footer,
  } : undefined;
  try {
    const entries = relay.scopedGroupReplyChunks({
      text, message: c.messageId === null ? {} : { id: c.messageId }, thread: {}, messages: [], config, formatter, env, deliveryType,
    });
    return { entries: entries.map(encEntry), needsYouPart: relay.needsYouReplyPart(entries, needsYouText) };
  } catch (error) {
    return { entries: { error: error.message }, needsYouPart: null };
  }
}

function evaluate(c) {
  switch (c.fn) {
    case 'limit': {
      const config = c.config === null ? {} : { maxReplyChars: c.config };
      const env = c.env === null ? {} : { ORKESTR_WHATSAPP_MAX_REPLY_CHARS: c.env };
      return relay.scopedGroupReplyLimit(config, env);
    }
    case 'header': return enc(relay.scopedReplyHeader({ label: expand(c.label), timerId: c.timerId }));
    case 'delivery': return relay.scopedReplyDeliveryType({ label: expand(c.label), timerId: c.timerId, postAuthor: c.postAuthor });
    case 'preview': return enc(relay.scopedReplyPreview(expand(c.text), c.limit));
    case 'parts': return relay.scopedReplyParts(expand(c.text), c.size, c.prefix)?.map(enc) ?? null;
    case 'document_name': return relay.scopedReplyDocumentName(c.seed);
    case 'strip': return enc(stripWhatsAppDebugFooter(expand(c.text)));
    case 'chunks': {
      const text = expand(c.text);
      return runChunks(c, text, c.deliveryType, text);
    }
    case 'timer': {
      const answer = expand(c.answerText);
      const label = timerLabel(expand(c.parentText));
      const fields = { label, timerId: c.timerId, postAuthor: c.postAuthor };
      const header = relay.scopedReplyHeader(fields);
      const deliveryType = relay.scopedReplyDeliveryType(fields);
      const text = timerText(header, answer);
      return { label: enc(label), header: enc(header), deliveryType, text: enc(text), ...runChunks(c, text, deliveryType, answer) };
    }
    default: throw new Error(`unknown fn ${c.fn}`);
  }
}

const cases = [];
const add = (fn, name, fields) => cases.push({ name, fn, ...fields });
const chunkDefaults = { deliveryType: 'final', replyPrefix: '', maxReplyChars: null, env: null, formatter: true, footer: null, messageId: 'msg-1' };
const chunk = (name, text, fields = {}) => add('chunks', name, { text, ...chunkDefaults, ...fields });
const timerDefaults = { replyPrefix: '', maxReplyChars: null, env: null, formatter: true, footer: null, messageId: 'answer-1' };
const timer = (name, parentText, timerId, postAuthor, answerText, fields = {}) =>
  add('timer', name, { parentText, timerId, postAuthor, answerText, ...timerDefaults, ...fields });
const UUID = '123e4567-e89b-12d3-a456-426614174000';
const NEEDS = '\n\n—\n*Needs you here (2)*\n1. Approve the draft\n2. Send the invoice';
const WORK = '\n\n—\n*This thread*\n🔵 Working · Build the image\n🟢 Verified · Tests pass';
const FOOTER = 'dbg: m:fixture-model r:high q:0';
const sentences = n => rep('This is a sentence. ', n);
const paragraphs = (count, words) => rep([para(words), '\n\n'], count);

// scopedGroupReplyLimit: config, then env, then default; clamped.
for (const [name, config, env] of [
  ['limit_default', null, null], ['limit_config', '8000', null], ['limit_blank_config_env', '  ', '9000'],
  ['limit_nan_config_env', 'abc', '7000'], ['limit_below_min', '500', null], ['limit_above_max', '999999', null],
  ['limit_hex', '0x1F40', null], ['limit_exponent', '1e4', null], ['limit_fraction_padded', ' 2500.9 ', null],
  ['limit_infinity_skipped', 'Infinity', '3000'], ['limit_separator_nan', '1_000', null], ['limit_binary', '0b11111010000', null],
  ['limit_octal', '0o17500', null], ['limit_plus', '+3000', null], ['limit_leading_dot', '.5e4', null],
  ['limit_trailing_dot', '5.', null], ['limit_nbsp_bom_padded', ' 4000﻿', null], ['limit_negative', '-5', null],
  ['limit_nel_not_space', null, '\u0085 5000'], ['limit_overflow_env', '1e400', '2000'], ['limit_bare_hex_prefix', '0x', null],
  ['limit_signed_hex_nan', '-0x10', null], ['limit_config_beats_env', '2000', '1000'], ['limit_env_only', null, '12000'],
]) add('limit', name, { config, env });

// scopedReplyHeader for every timer id class.
for (const [name, timerId] of [
  ['uuid', UUID], ['uuid_upper', UUID.toUpperCase()], ['uuid_padded', ` ${UUID} `], ['post', 'post'], ['status', 'status'],
  ['work_status', 'work-status'], ['web', 'web'], ['web_progress', 'web-progress'], ['task_update', 'task-update'],
  ['task_update_progress', 'task-update-progress'], ['local_reply', 'local-reply'], ['digest', 'digest'], ['ledger', 'ledger'],
  ['fast', 'fast'], ['empty', ''], ['blank', '   '], ['not_uuid', '123e4567-e89b-12d3-a456-42661417400g'],
]) add('header', `header_${name}`, { label: 'Daily digest', timerId });
for (const [name, label] of [
  ['empty_label', ''], ['blank_label', ' \r\n '], ['multiline_label', 'Line one\r\nLine two'], ['long_label', rep('L', 130)],
  ['label_cut_in_surrogate', [rep('a', 119), '😀 tail']], ['label_bom_ideographic_space', '﻿Padded　'],
]) add('header', `header_${name}`, { label, timerId: '' });

// scopedReplyDeliveryType for timer ids and post authors.
for (const [name, label, timerId, postAuthor] of [
  ['post_label_operator', 'Operator', 'post', ''], ['post_label_system', 'System', 'post', ''],
  ['post_label_question', 'Question', 'post', ''], ['post_label_coordinator', 'Coordinator', 'post', ''],
  ['post_author_operator', 'Note', 'post', 'operator'], ['post_author_operator_padded', 'Note', 'post', ' OPERATOR '],
  ['post_author_system_literal', 'Operator', 'post', 'system'], ['post_author_coordinator', 'Operator', 'post', 'coordinator'],
  ['post_author_question', 'Note', 'post', 'question'], ['post_author_blank', 'Operator', 'post', '  '],
  ['post_label_padded', '  operator\n', 'post', ''], ['post_label_prototype_key', 'constructor', 'post', ''],
  ['post_case_sensitive_id', 'Operator', 'Post', ''], ['status', 'x', 'status', ''], ['status_padded', 'x', ' status ', ''],
  ['work_status', 'x', 'work-status', ''], ['web_progress', 'x', 'web-progress', ''],
  ['task_update_progress', 'x', 'task-update-progress', ''], ['web', 'x', 'web', ''], ['task_update', 'x', 'task-update', ''],
  ['local_reply', 'x', 'local-reply', ''], ['digest', 'x', 'digest', ''], ['ledger', 'x', 'ledger', ''], ['fast', 'x', 'fast', ''],
  ['empty', 'x', '', ''], ['uuid', 'Operator', UUID, 'operator'],
]) add('delivery', `delivery_${name}`, { label, timerId, postAuthor });

// scopedReplyPreview: boundaries, grapheme-safe hard cuts, whitespace.
for (const [name, text, limit] of [
  ['short_untouched', 'Hello world.  ', 100], ['exact_limit', rep('x', 100), 100],
  ['paragraph', [rep('a', 80), '\n\n', rep('b', 40)], 100],
  ['paragraph_before_floor_line', [rep('a', 50), '\n\n', rep('b', 30), '\n', rep('c', 40)], 100],
  ['sentence', sentences(10), 100], ['sentence_closers', rep('He said "Stop!" Then ', 8), 100],
  ['sentence_cjk', rep('日本語の文です。　', 15), 100], ['sentence_ellipsis', rep('Wait for it… ', 12), 100],
  ['sentence_interrobang', rep('Really?! Yes. ', 10), 100], ['sentence_at_window_end', [rep('x', 90), '. ', rep('y', 20)], 91],
  ['sentence_punct_before_floor', [rep('x', 70), '.', rep(')', 10), ' ', rep('y', 40)], 100],
  ['space', rep('word ', 30), 100], ['tab', rep('word\t', 30), 100], ['hard_cut', rep('x', 300), 100],
  ['zwj_family', [rep('x', 95), rep('👨‍👩‍👧‍👦', 5)], 100], ['flags', rep('🇩🇪', 60), 101],
  ['flags_offset', ['x', rep('🇩🇪🇫🇷', 30)], 100], ['flags_after_newline', [rep('y', 30), '\n', rep('🇫🇷', 40)], 100],
  ['skin_tones', rep('👍🏽', 40), 102], ['combining_marks', rep('é̂', 50), 100],
  ['giant_grapheme_after_line', ['abc\n', 'e', rep('́', 300)], 100], ['giant_grapheme_at_start', ['e', rep('́', 300)], 100],
  ['giant_emoji_surrogate_safe', ['👍', rep('🏽', 100)], 101], ['devanagari_conjunct', rep('क्ष', 40), 100],
  ['crlf_lines', rep('line text\r\n', 12), 100], ['crlf_straddles_limit', [rep('a', 99), '\r\n', rep('b', 50)], 100],
  ['bom_nbsp_trimmed', [rep('word ', 18), 'abc﻿ ', ' ', rep('z', 40)], 100],
  ['nel_kept', [rep('word ', 18), 'abc\u0085\u0085', ' ', rep('z', 40)], 100],
  ['limit_one_lone_surrogate', '👍abc', 1], ['limit_zero', 'abc def', 0],
  ['whitespace_head_fallback', [rep(' ', 80), '\n', rep('z', 50)], 100],
  ['ideographic_space_not_cut', [rep('x', 90), '　', rep('y', 40)], 100],
]) add('preview', `preview_${name}`, { text, limit });

// scopedReplyParts with small sizes so the fixture stays readable.
for (const [name, text, size, prefix] of [
  ['sentences', sentences(15), 100, ''], ['sentences_prefix', sentences(15), 100, 'Bot:'],
  ['oversized_prefix', sentences(15), 100, 'p'.repeat(45)], ['prefix_at_half', sentences(15), 100, 'p'.repeat(41)],
  ['over_sixteen', rep('word ', 400), 100, ''], ['exactly_sixteen', rep([rep('w', 85), '\n\n'], 16), 100, ''],
  ['seventeen', rep([rep('w', 85), '\n\n'], 17), 100, ''], ['padded', ['  \n ', rep('abc ', 40), '\n\n  '], 100, ''],
  ['empty', '', 100, ''], ['blank', ' \n\t ', 100, 'Bot:'], ['emoji_prefix', sentences(15), 100, '🤖 Bot'],
  ['emoji_no_space', rep('😀', 200), 100, ''], ['default_size', paragraphs(10, 200), 4000, ''],
]) add('parts', `parts_${name}`, { text, size, prefix });

for (const [name, seed] of [['id', 'msg-1'], ['empty', ''], ['unicode', 'ünïcødé 👍'], ['long', 'seed-'.repeat(100)]])
  add('document_name', `document_name_${name}`, { seed });

// stripWhatsAppDebugFooter (the formatter strip chunks applies first).
for (const [name, text] of [
  ['dbg', 'Answer\n\ndbg: m:gpt q:0'], ['layer_quota_queue', 'Answer\n\n⚡ Quick: 2s\ncodex 5h 10%\nclaude 5h 2%\nq: 0 load 1.2'],
  ['quota_help', 'Answer\n\ncodex 5h\nclaude 7d\nq: 0 help:/help'], ['quota_no_help', 'Answer\n\ncodex 5h\nq: 0 load 1'],
  ['stacked', 'Answer\n\ndbg: a\n\n🤖 b\n\n🧠 Deep: c'], ['nine_stacked', ['Answer', rep('\ndbg: x', 9)]],
  ['newline_only_before', '\ndbg: x'], ['alone', 'dbg: x'], ['case_insensitive', 'Answer\nDBG: X\nCODEX 1\nQUEUE: 2'],
  ['help_case_insensitive', 'Answer\nq: 1 HELP:/HELP'], ['bom_after', 'Answer\n\ndbg: 1﻿'], ['nel_after', 'Answer\n\ndbg: 1\n\u0085'],
  ['provider_word_boundary', 'Answer\n\ndbg: x\ncodex5 y'], ['three_providers_help', 'Answer\ncodex a\ncodex b\ncodex c\nq: 1 help:/help'],
  ['three_providers_header', 'Answer\ndbg: h\ncodex a\ncodex b\ncodex c\nq: 1'], ['crlf', 'Answer\r\n\r\ndbg: 1\r\n'],
  ['inline_not_stripped', 'Answer dbg: x'], ['blank_line_inside', 'Answer\n\ndbg: x\n\nq: 1'],
  ['coordinator_layer', 'Answer\n🧠 Coordinator: idle\nclaude 5h 1%'], ['arbitrary_line_kept', 'Answer\n\ndbg: m\nline two'],
  // JS whitespace (U+FEFF trimmed, U+0085 kept), footer-only texts and the pass limit.
  ['empty', ''], ['whitespace_only', ' \n\t\ufeff\u3000 '], ['footer_only_padded', ' \n\n\tdbg: x\n '],
  ['footer_only_bom', '\ufeff\ndbg: x\ufeff'], ['footer_only_nel_before', '\u0085\ndbg: x'],
  ['footer_only_nel_after', '\ndbg: x\n\u0085'], ['footer_only_ideographic_space', '\u3000\ndbg: x'],
  ['footer_only_crlf', '\r\ndbg: x\r\n'], ['footer_only_indented', '  dbg: x'],
  ['nbsp_before_footer', 'Answer\u00a0\ndbg: x'], ['nbsp_inside_footer_line', 'Answer\u00a0\n\u00a0dbg: x'],
  ['line_separator_not_newline', 'Answer\u2028dbg: x'], ['eight_stacked', ['Answer', rep('\ndbg: x', 8)]],
  ['only_stacked', rep('\ndbg: x', 3)], ['only_nine_stacked', rep('\ndbg: x', 9)],
  ['only_quota_help', '\ncodex 5h\nclaude 1\nq: 0 help:/help'],
  ['quota_help_provider_first_line', 'codex 5h\nq: 0 help:/help'],
  ['quota_help_two_providers_first_line', 'codex a\nclaude b\nq: 1 help:/help'],
  ['header_first_line_help', 'dbg: h\nq: 1 help:/help'],
  ['header_first_line_provider_help', 'dbg: h\ncodex a\nq: 1 help:/help'],
  ['header_first_line_no_help', 'dbg: h\ncodex a\nq: 1'],
  ['bom_body_nel_footer', '\ufeffAnswer\u0085\n\ndbg: x\ufeff\n'],
]) add('strip', `strip_${name}`, { text });

// Seeded random texts (stored literally) over boundary-relevant pieces.
let seed = 0x5eed1234;
const random = () => {
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
};
const pick = items => items[Math.floor(random() * items.length)];
const PIECES = ['a', 'b', 'word', ' ', ' ', '\n', '\n\n', '\r\n', '\t', '.', '!', '?', '…', '"', ')', '”', '　', '﻿',
  ' ', '\u0085', '👍', '🏽', '‍', '👩', '🇩', '🇪', '́', 'क', '्', 'ष', '😀'];
const randomText = length => Array.from({ length }, () => pick(PIECES)).join('');
for (let i = 0; i < 30; i++) add('preview', `preview_random_${i}`, { text: randomText(20 + Math.floor(random() * 60)), limit: 4 + Math.floor(random() * 40) });
for (let i = 0; i < 12; i++) add('parts', `parts_random_${i}`, { text: randomText(60 + Math.floor(random() * 120)), size: 30 + Math.floor(random() * 30), prefix: pick(['', 'Bot:', '🤖']) });
const LINES = ['Answer', 'dbg: x', 'DBG: y', '🤖 c', '⚡ Quick: 1s', '🧠 Deep: 2s', '🧠 Coordinator: z', 'codex 5h', 'Claude 7d', 'codex5',
  'q: 0', 'queue: 1 help:/help', 'q: 2 HELP:/help', '', ' ', '﻿', 'text help:/help'];
for (let i = 0; i < 20; i++) {
  const lines = Array.from({ length: 2 + Math.floor(random() * 7) }, () => pick(LINES));
  add('strip', `strip_random_${i}`, { text: lines.join(pick(['\n', '\n', '\n\n', '\r\n'])) });
}
// Footer lines at the text start and whitespace-only lines, joined the same way.
const EDGE_LINES = ['dbg: a', 'codex 1', 'claude 2', 'q: 3 help:/help', 'queue: 4', '🤖 e', '\ufeff', '\u0085', ' ', '\u3000', '', 'Body'];
for (let i = 0; i < 24; i++) {
  const lines = Array.from({ length: 1 + Math.floor(random() * 5) }, () => pick(EDGE_LINES));
  add('strip', `strip_edge_random_${i}`, { text: lines.join(pick(['\n', '\n', '\r\n', '\n \n'])) });
}

// scopedGroupReplyChunks.
chunk('chunks_short_plain', 'Hello there.');
chunk('chunks_short_untrimmed', '  Hello there.\n\n');
chunk('chunks_prefix_added', 'Answer', { replyPrefix: '🤖 Bot:' });
chunk('chunks_prefix_leading_case_insensitive', 'bot: answer', { replyPrefix: 'Bot:' });
chunk('chunks_prefix_trimmed', 'Answer', { replyPrefix: '  Bot:  ' });
chunk('chunks_prefix_final_sigma_differs', 'ασ answer', { replyPrefix: 'ΑΣ' });
chunk('chunks_prefix_final_sigma_matches', 'ΑΣ answer', { replyPrefix: 'ΑΣ' });
chunk('chunks_prefix_dotted_capital_i', 'i̇nfo: x', { replyPrefix: 'İnfo' });
chunk('chunks_footer_short', 'Answer', { footer: FOOTER });
chunk('chunks_footer_too_large', 'Answer', { footer: rep('f', 4001) });
chunk('chunks_footer_too_large_blank_reply', '  ', { footer: rep('f', 4001) });
chunk('chunks_footer_at_max', 'Answer', { footer: rep('f', 4000) });
chunk('chunks_empty', '');
chunk('chunks_empty_with_prefix', '', { replyPrefix: 'Bot:' });
chunk('chunks_old_footer_replaced', 'Answer\n\ndbg: old\ncodex 5h 1%', { footer: 'dbg: new' });
chunk('chunks_no_formatter_keeps_footer', 'Answer\n\ndbg: old\ncodex 5h 1%', { formatter: false });
chunk('chunks_only_footer', '\ndbg: x');
chunk('chunks_only_footer_with_prefix', '\ndbg: x', { replyPrefix: 'Bot:' });
chunk('chunks_stacked_footers', 'Answer\n\ndbg: a\n\ndbg: b', { footer: FOOTER });
chunk('chunks_needs_you_final', `Answer${NEEDS}`, { footer: FOOTER });
chunk('chunks_needs_you_progress', `Answer${NEEDS}`, { footer: FOOTER, deliveryType: 'progress' });
chunk('chunks_needs_you_timer_reply', `Answer${NEEDS}`, { deliveryType: 'timer_reply' });
chunk('chunks_needs_you_router_update', `Answer${NEEDS}`, { deliveryType: 'router_update' });
chunk('chunks_needs_you_five_lines', 'Answer\n\n—\n*Needs you here (5)*\na\nb\nc\nd\ne');
chunk('chunks_needs_you_zero', 'Answer\n\n—\n*Needs you here (0)*\na');
chunk('chunks_needs_you_untrimmed', `\n Answer${NEEDS}\n\n `, { footer: FOOTER });
chunk('chunks_work_block', `Answer${WORK}`, { footer: FOOTER });
chunk('chunks_work_and_needs_you', 'Answer\n\n—\n*This thread*\n🟡 Waiting · CI run\n\n—\n*Needs you here (1)*\nApprove the deploy', { footer: FOOTER });
chunk('chunks_work_141_code_points', ['Answer\n\n—\n*This thread*\n🟠 Needs you · ', rep('x', 141)]);
chunk('chunks_work_140_emoji', ['Answer\n\n—\n*This thread*\n🔴 Blocked · ', rep('😀', 140)], { footer: FOOTER });
chunk('chunks_work_trailing_newline', 'Answer\n\n—\n*This thread*\n🔴 Blocked · Waiting on keys\n');
chunk('chunks_work_six_lines', ['Answer\n\n—\n*This thread*', rep('\n🔵 Working · step', 6)]);
chunk('chunks_work_progress_kept', `Answer${WORK}`, { deliveryType: 'progress' });
chunk('chunks_bom_trimmed', '﻿Answer﻿');
chunk('chunks_nel_kept', '\u0085Answer');
chunk('chunks_crlf_short', 'Answer\r\nline2\r\n', { footer: FOOTER });
chunk('chunks_exact_part', rep('x', 4000), { footer: FOOTER });
chunk('chunks_part_plus_one', rep('x', 4001), { footer: FOOTER });
chunk('chunks_multipart_paragraphs', paragraphs(10, 200), { footer: FOOTER });
chunk('chunks_multipart_prefix', paragraphs(10, 200), { replyPrefix: 'Bot:', footer: FOOTER });
chunk('chunks_multipart_prefix_leading', ['BOT: ', paragraphs(10, 200)], { replyPrefix: 'Bot:' });
chunk('chunks_multipart_sentences', sentences(600));
chunk('chunks_multipart_crlf', rep('line of text here\r\n', 700));
chunk('chunks_multipart_zwj', rep('👨‍👩‍👧‍👦', 1000));
chunk('chunks_multipart_flags', rep('🇩🇪', 3000));
chunk('chunks_multipart_combining', rep('é', 5000));
chunk('chunks_multipart_needs_you_work', [paragraphs(10, 200), WORK, NEEDS], { footer: FOOTER });
chunk('chunks_multipart_progress', [paragraphs(10, 200), NEEDS], { deliveryType: 'progress', footer: FOOTER });
chunk('chunks_over_sixteen_parts_document', paragraphs(18, 599), { maxReplyChars: '60000', messageId: 'msg-doc' });
chunk('chunks_exactly_sixteen_parts', paragraphs(16, 599), { maxReplyChars: '60000' });
chunk('chunks_over_limit_document', sentences(400), { maxReplyChars: '5000', footer: FOOTER });
chunk('chunks_over_limit_no_message_id', sentences(400), { maxReplyChars: '5000', messageId: null });
chunk('chunks_over_limit_empty_message_id', sentences(400), { maxReplyChars: '5000', messageId: '' });
chunk('chunks_over_limit_needs_you', [sentences(400), NEEDS], { maxReplyChars: '5000', footer: FOOTER });
chunk('chunks_env_limit', rep('word ', 300), { env: '1000' });
chunk('chunks_config_beats_env', rep('word ', 500), { maxReplyChars: '2000', env: '1000' });
chunk('chunks_oversized_prefix_document', rep('abc ', 1500), { replyPrefix: rep('P', 2100) });
chunk('chunks_truncated_document', rep('abc. ', 400001), { messageId: 'msg-big' });
const embedded = (name, block, fields = {}) =>
  chunk(`chunks_embedded_${name}`, [sentences(250), '\n\n', block], { formatter: false, ...fields });
embedded('dbg', 'dbg: m:fixture\nq: 0 load 0.1');
embedded('robot', '🤖 codex gpt-5 high\ncodex 5h 10%\nq: 0');
embedded('quick', '⚡ Quick: replied in 2s\n🧠 Deep: working');
embedded('deep', '🧠 Deep: done in 40s');
embedded('coordinator', '🧠 Coordinator: idle');
embedded('help', 'codex 5h 10% · 7d 3%\nclaude 5h 2%\nq: 0 · load 0.2 · help:/help');
embedded('queue_help', 'queue: 2 help:/help');
embedded('six_lines', 'dbg: a\nb\nc\nd\ne\nf');
embedded('no_space', 'dbg:x');
embedded('upper_case', 'DBG: x');
embedded('help_three_providers', 'codex a\ncodex b\nclaude c\nq: help:/help');
embedded('with_footer_ignored', 'dbg: m\nline two\nline three', { formatter: true, footer: FOOTER });
embedded('kept_by_strip', 'dbg: m\nline two\nline three', { formatter: true });
embedded('too_long', ['dbg: ', rep('y', 4100)]);
embedded('over_limit', 'dbg: x', { maxReplyChars: '3000' });
chunk('chunks_single_part_after_embedded', [rep('x ', 1995), '\n\ndbg: ', rep('y', 20)], { formatter: false });
chunk('chunks_prefix_only_lead_undefined', ['Bot\n\ndbg: ', rep('z', 3993)], { formatter: false, replyPrefix: 'Bot' });

// Pseudo-timer replies: label, header line, delivery type, then chunks.
timer('timer_uuid', 'Scheduled timer: Daily digest', UUID, '', 'Here is the digest.', { footer: FOOTER });
timer('timer_uuid_upper', 'Daily digest', UUID.toUpperCase(), '', 'Done.');
timer('timer_empty_id', '', '', '', 'Reminder text');
timer('timer_label_multiline', 'Scheduled timer:\n  Report\r\nweekly', '', '', 'Report body');
timer('timer_post_label_operator', 'Operator', 'post', '', `Alert${NEEDS}`, { footer: FOOTER });
timer('timer_post_question', 'Question', 'post', '', `Which one?${NEEDS}`);
timer('timer_post_author_operator', 'Coordinator note', 'post', 'operator', 'Notice');
timer('timer_post_author_system', 'Operator', 'post', 'system', 'Notice');
timer('timer_post_coordinator', 'Coordinator', 'post', 'coordinator', `Plan${WORK}`, { footer: FOOTER });
timer('timer_status', 'Still working', 'status', '', `Still working…${WORK}`);
timer('timer_work_status', 'Work', 'work-status', '', 'Working on it');
timer('timer_web', 'Web', 'web', '', 'Web answer');
timer('timer_web_progress', 'Web', 'web-progress', '', 'Searching');
timer('timer_task_update', 'Task', 'task-update', '', 'Task updated');
timer('timer_task_update_progress', 'Task', 'task-update-progress', '', 'Task running');
timer('timer_local_reply', 'Local', 'local-reply', '', 'Local reply');
timer('timer_digest', 'Digest', 'digest', '', 'Digest text');
timer('timer_ledger', 'Ledger', 'ledger', '', 'Ledger text');
timer('timer_fast', 'Quick', 'fast', '', 'Quick answer', { replyPrefix: 'Bot:', footer: FOOTER });
timer('timer_leading_whitespace_answer', 'Scheduled timer: Check', UUID, '', '  \nHello');
timer('timer_long_multipart', 'Scheduled timer: Weekly report', UUID, '', [paragraphs(10, 200), NEEDS], { footer: FOOTER });
timer('timer_long_document', 'Scheduled timer: Weekly report', UUID, '', sentences(400), { maxReplyChars: '5000' });

const lossyCases = [];
for (const c of cases) {
  lossy = false;
  c.expect = evaluate(c);
  if (lossy) lossyCases.push(c.name);
}
const fixture = {
  source: 'Legacy v1-live-connectors-20261217 packages/connectors/src: whatsapp-scoped-group-formatting.js, '
    + 'whatsapp-scoped-remote-timer-replies.js (timer text join), whatsapp-formatting.js (stripWhatsAppDebugFooter)',
  generator: 'tests/contracts/whatsapp/v1/egress/gen_relay.mjs',
  lossy: lossyCases,
  cases,
};
const output = `${JSON.stringify(fixture, null, 1)}\n`;
const target = fileURLToPath(new URL('relay.json', import.meta.url));
if (check) {
  const current = await readFile(target, 'utf8').catch(() => '');
  if (current !== output) {
    console.error(`relay.json differs from the pinned JS output (${cases.length} cases)`);
    process.exit(1);
  }
  console.log(`relay.json matches (${cases.length} cases, strip from ${stripOrigin})`);
} else {
  await writeFile(target, output);
  console.log(`wrote relay.json (${cases.length} cases, strip from ${stripOrigin}, lossy: ${lossyCases.join(', ') || 'none'})`);
}

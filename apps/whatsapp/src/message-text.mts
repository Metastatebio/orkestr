import type { ProviderMessage } from './provider.mjs';
import { record } from './wire.mjs';

const MAX_NAME = 200;
const MAX_CONTACT_VALUE = 80;
/** Core refuses a text of more than 32 KiB. */
const MAX_CARDS_BYTES = 30 * 1024;
const MAX_VALUES_PER_CARD = 5;
const MAX_POLL_OPTIONS = 20;

/** Types that WhatsApp writes itself, or whose content also arrives as messages of its own. */
const NOTICES = new Set(['gp2', 'e2e_notification', 'notification', 'notification_template', 'group_notification',
  'broadcast_notification', 'protocol', 'debug', 'revoked', 'album']);

/** One line of plain text, at most `max` characters. */
function line(value: unknown, max: number) {
  if (typeof value !== 'string') return '';
  // Without line breaks, control characters and characters that turn the reading direction.
  const text = value.replace(/[\p{Cc}\s\u202a-\u202e\u2066-\u2069]+/gu, ' ').trim();
  const characters = [...text];
  return characters.length > max ? `${characters.slice(0, max).join('')}…` : text;
}

/**
 * A text that somebody else may have written, in quotation marks. It can neither end them nor
 * look like one of the bracketed notes that Core and this file put into a message.
 */
function quoted(value: unknown, max = MAX_NAME) {
  const text = line(value, max).replace(/["“”]/g, "'").replace(/\[/g, '(').replace(/\]/g, ')');
  return text && `"${text}"`;
}

/** A phone number or email address stands without quotation marks only if it looks like one. */
function contactValue(value: string, form: RegExp) {
  const text = line(value, MAX_CONTACT_VALUE);
  return form.test(text) ? text : quoted(text);
}
const PHONE = /^(?=.*[0-9])[0-9+().\/ -]+$/;
const EMAIL = /^[\w.+%-]+@[\w.-]+$/;

function unescaped(value: string) {
  return value.replace(/\\([\\,;nN])/g, (_, character: string) => character.toLowerCase() === 'n' ? ' ' : character);
}

/** Name, phone numbers and email addresses of one vCard. Everything else, such as its photo, is left out. */
function contactCard(vcard: unknown, displayName: unknown) {
  let name = '';
  let company = '';
  const phones: string[] = [];
  const emails: string[] = [];
  // A line that starts with a space continues the one before it.
  const lines = typeof vcard === 'string' ? vcard.replace(/\r?\n[ \t]/g, '').split(/\r?\n/) : [];
  for (const item of lines) {
    const [, property, parameters = '', value = ''] = /^(?:[\w-]+\.)?([A-Za-z-]+)((?:;[^:]*)?):(.*)$/.exec(item) ?? [];
    switch (property?.toUpperCase()) {
      case 'FN': name ||= unescaped(value); break;
      case 'ORG': company ||= unescaped(value.replace(/(?<!\\);/g, ' ')); break;
      case 'TEL': phones.push(contactValue(unescaped(value), PHONE) || contactValue(/;waid=(\d+)/i.exec(parameters)?.[1] ?? '', PHONE)); break;
      case 'EMAIL': emails.push(contactValue(unescaped(value), EMAIL)); break;
    }
  }
  const values = [phones, emails].flatMap(list => [...new Set(list.filter(Boolean))].slice(0, MAX_VALUES_PER_CARD));
  const parts = [quoted(displayName) || quoted(name) || quoted(company), ...values].filter(Boolean);
  return `[Contact card] ${parts.join(', ') || 'without a name or number'}`;
}

function place(raw: Record<string, unknown>) {
  // The library gives the name and the address in one text, one line each.
  const [name, ...address] = typeof raw.loc === 'string' ? raw.loc.split('\n') : [];
  const { lat, lng } = raw;
  const position = typeof lat === 'number' && typeof lng === 'number' && Number.isFinite(lat) && Number.isFinite(lng)
    ? `${lat}/${lng}` : 'position not available';
  const label = raw.isLive === true ? '[Live location, only where it started]' : '[Location]';
  return `${label} ${[quoted(name), quoted(address.join(' ')), position, quoted(raw.comment)].filter(Boolean).join(', ')}`;
}

function poll(raw: Record<string, unknown>) {
  const options = (Array.isArray(raw.pollOptions) ? raw.pollOptions : [])
    .map(option => quoted(record(option) ? option.name : option)).filter(Boolean).slice(0, MAX_POLL_OPTIONS);
  return `[Poll] ${quoted(raw.pollName) || 'without a question'}, options: ${options.join(', ') || 'none'}`;
}

/** Contact cards, a location or a poll as text, or undefined for every other type. */
export function readableText({ type, rawData }: Pick<ProviderMessage, 'type' | 'rawData'>): string | undefined {
  const raw = record(rawData) ? rawData : {};
  switch (type as string) {
    case 'vcard': return contactCard(raw.body, raw.vcardFormattedName);
    case 'multi_vcard': {
      const cards = Array.isArray(raw.vcardList) ? raw.vcardList : [];
      const lines: string[] = [];
      let bytes = 0;
      for (const card of cards) {
        const text = record(card) ? contactCard(card.vcard, card.displayName) : contactCard('', '');
        bytes += Buffer.byteLength(text) + 1;
        if (bytes > MAX_CARDS_BYTES) {
          lines.push(`[Contact card] and ${cards.length - lines.length} more`);
          break;
        }
        lines.push(text);
      }
      return lines.join('\n') || contactCard('', '');
    }
    // `body` of a location is its small picture, not text.
    case 'location': return place(raw);
    case 'poll_creation': return poll(raw);
    default: return undefined;
  }
}

/** The type to log for a message that nobody passes on, or undefined for a notice of WhatsApp itself. */
export function droppedType(type: unknown): string | undefined {
  if (typeof type !== 'string' || !/^[a-z0-9_]{1,64}$/.test(type)) return 'other';
  return NOTICES.has(type) ? undefined : type;
}

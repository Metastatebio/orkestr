// Runs the installed library's own Client.sendMessage and page code, as patched by the build.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { test } from 'node:test';
import { createContext, runInContext } from 'node:vm';
import whatsapp from 'whatsapp-web.js';

const chatId = '100-200@g.us';
const own = '51346@lid';

/** A page with the WhatsApp Web modules a text send needs. Like the browser, it shares no objects with Node. */
function page({ found = false, resolves = true, convertible = true, requested = chatId, filed = chatId } = {}) {
  const library = createRequire(createRequire(import.meta.url).resolve('whatsapp-web.js'));
  // The same file that the installed Client.js loads into the page.
  const { LoadUtils } = createRequire(library.resolve('./src/Client.js'))('./util/Injected/Utils') as { LoadUtils: () => void };
  const context = createContext({ options: { found, resolves, convertible, filed, own } });
  runInContext(`
    globalThis.window = globalThis;
    globalThis.calls = { send: 0, lookup: 0 };
    class Wid { constructor(id) { this.$1 = id; } isLid() { return false; } isGroup() { return true; } isStatus() { return false; } }
    // Current WhatsApp Web builds keep the serialized key in $1.
    class MsgKey { constructor(key) { Object.assign(this, { fromMe: true, remote: key.to, id: key.id });
      this.$1 = ['true', key.to.$1, key.id, key.participant.$1].join('_'); }
      static async newId() { return '3EB0FIXTURE'; } }
    const chat = { id: new Wid(options.filed), groupMetadata: { isLidAddressingMode: true } };
    let stored;
    const modules = {
      WAWebWidFactory: { createWid: id => new Wid(id), asUserWidOrThrow: wid => wid },
      WAWebChatGetters: { getIsNewsletter: () => false, getIsBroadcast: () => false },
      WALinkify: { findLink: () => undefined, findLinks: () => { if (!options.convertible) throw new Error('private text'); return []; } },
      WAWebUserPrefsMeUser: { getMaybeMeLidUser: () => new Wid(options.own), getMaybeMePnUser: () => new Wid('1@c.us') },
      WAWebMsgKey: MsgKey,
      WAWebGetEphemeralFieldsMsgActionsUtils: { getEphemeralFields: () => ({}) },
      WAWebCollections: {
        Chat: { get: () => chat },
        Msg: { get: key => { calls.lookup += 1; return options.found && key === stored.id.$1 ? stored : undefined; } },
      },
      WAWebSendMsgChatAction: { addAndSendMsgToChat: (target, message) => {
        calls.send += 1;
        stored = { ...message, serialize: () => ({ ...message }) };
        return [Promise.resolve(options.resolves ? stored : undefined), Promise.resolve({ messageSendResult: 'OK' })];
      } },
    };
    window.require = name => { if (!modules[name]) throw new Error('unexpected module ' + name); return modules[name]; };
  `, context);
  runInContext(`(${LoadUtils.toString()})()`, context);
  const client = new whatsapp.Client({}) as unknown as {
    pupPage: unknown; sendMessage(chat: string, text: string, options: object): Promise<whatsapp.Message | undefined>;
  };
  client.pupPage = {
    evaluate: async (operation: (...args: unknown[]) => unknown, ...args: unknown[]) => {
      const json = await runInContext(
        `(async () => JSON.stringify(await (${operation.toString()})(...${JSON.stringify(args)})))()`, context) as string | undefined;
      return json === undefined ? undefined : JSON.parse(json);
    },
  };
  return {
    send: () => client.sendMessage(requested, 'fixture text', { sendSeen: false, linkPreview: false, parseVCards: false, ignoreQuoteErrors: false }),
    calls: () => ({ ...(runInContext('calls', context) as { send: number; lookup: number }) }),
  };
}

const facts = (sent: whatsapp.Message | undefined) => sent && [sent.fromMe, sent.to, sent.id._serialized, sent.ack];
const complete = [true, chatId, `true_${chatId}_3EB0FIXTURE_${own}`, 0];

test('a sent message that the page cannot look up still returns its ID, from one send', async () => {
  const { send, calls } = page();
  const sent = await send();
  assert.deepEqual(facts(sent), complete);
  assert.equal(sent?.body, 'fixture text');
  assert.deepEqual(calls(), { send: 1, lookup: 0 });
});

test('a sent message whose conversion fails still returns the facts the leaf needs, from one send', async () => {
  const { send, calls } = page({ convertible: false });
  assert.deepEqual(facts(await send()), complete);
  assert.deepEqual(calls(), { send: 1, lookup: 0 });
});

test('a message filed under another chat ID is never returned as one of the requested chat', async () => {
  const phone = { requested: '4915@c.us', filed: '777@lid' };
  const failed = page({ ...phone, convertible: false });
  assert.equal(await failed.send(), undefined);
  assert.deepEqual(failed.calls(), { send: 1, lookup: 0 });
  // Converted normally, it names its own chat, and the leaf refuses a result for another chat.
  assert.equal((await page(phone).send())?.to, phone.filed);
});

test('the lookup stays the fallback when the send call resolves to nothing', async () => {
  const known = page({ resolves: false, found: true });
  assert.deepEqual(facts(await known.send()), complete);
  assert.deepEqual(known.calls(), { send: 1, lookup: 1 });
  const lost = page({ resolves: false });
  assert.equal(await lost.send(), undefined);
  assert.deepEqual(lost.calls(), { send: 1, lookup: 1 });
});

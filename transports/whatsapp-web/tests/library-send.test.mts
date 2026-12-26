// Runs the installed library's own Client.sendMessage and page code, as patched by the build.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import { test } from 'node:test';
import { createContext, runInContext } from 'node:vm';
import puppeteer, { type Page } from 'puppeteer';
import whatsapp from 'whatsapp-web.js';

const chatId = '100-200@g.us';
const own = '51346@lid';

const library = createRequire(createRequire(import.meta.url).resolve('whatsapp-web.js'));
// The same file that the installed Client.js loads into the page.
const { LoadUtils } = createRequire(library.resolve('./src/Client.js'))('./util/Injected/Utils') as { LoadUtils: () => void };
const plain = { sendSeen: false, linkPreview: false, parseVCards: false, ignoreQuoteErrors: false };

interface Fixture { found?: boolean; resolves?: boolean; model?: 'complete' | 'throws' | 'deep'; requested?: string; filed?: string; keyChat?: string }

/** The WhatsApp Web modules a send needs, as page code. */
function pageCode({ found = false, resolves = true, model = 'complete', filed = chatId, keyChat = filed }: Fixture) {
  return `{
    const options = ${JSON.stringify({ found, resolves, model, filed, keyChat, own })};
    globalThis.window = globalThis;
    globalThis.calls = { send: 0, lookup: 0 };
    class Wid { constructor(id) { this.$1 = id; } isLid() { return false; } isGroup() { return true; } isStatus() { return false; } }
    // Current WhatsApp Web builds keep the serialized key in $1.
    class MsgKey { constructor(key) { Object.assign(this, { fromMe: true, remote: new Wid(options.keyChat), id: key.id });
      this.$1 = ['true', options.keyChat, key.id, key.participant.$1].join('_'); }
      static async newId() { return '3EB0FIXTURE'; } }
    const chat = { id: new Wid(options.filed), groupMetadata: { isLidAddressingMode: true } };
    let stored;
    const nested = depth => { let value = {}; while (depth--) value = { value }; return value; };
    // Fields of the message model that Chrome cannot copy.
    const fields = { complete: {}, throws: { live: { get text() { throw new Error('private text'); } } }, deep: { live: nested(5000) } };
    const quoted = { unsafe: () => quoted, msgContextInfo: () => ({ quotedStanzaID: 'QUOTED' }) };
    const modules = {
      WAWebWidFactory: { createWid: id => new Wid(id), asUserWidOrThrow: wid => wid },
      WAWebChatGetters: { getIsNewsletter: () => false, getIsBroadcast: () => false },
      WALinkify: { findLink: () => undefined, findLinks: () => [] },
      WAWebUserPrefsMeUser: { getMaybeMeLidUser: () => new Wid(options.own), getMaybeMePnUser: () => new Wid('1@c.us') },
      WAWebMsgKey: MsgKey,
      WAWebGetEphemeralFieldsMsgActionsUtils: { getEphemeralFields: () => ({}) },
      WAWebCollections: {
        Chat: { get: () => chat },
        Msg: { get: key => { if (key === 'quoted-id') return quoted; calls.lookup += 1; return options.found && key === stored.id.$1 ? stored : undefined; } },
      },
      WAWebMsgReply: { canReplyMsg: () => true },
      WAWebSendMsgChatAction: { addAndSendMsgToChat: (target, message) => {
        calls.send += 1;
        calls.quoted = message.quotedStanzaID; calls.media = message.mediaKey;
        stored = { ...message, serialize: () => ({ ...message, ...fields[options.model] }) };
        return [Promise.resolve(options.resolves ? stored : undefined), Promise.resolve({ messageSendResult: 'OK' })];
      } },
    };
    window.require = name => { if (!modules[name]) throw new Error('unexpected module ' + name); return modules[name]; };
    (${LoadUtils.toString()})();
    // The upload itself is not part of this test.
    window.WWebJS.processMediaData = async () => ({ mediaKey: 'KEY', type: 'document' });
  }`;
}

type Sender = { pupPage: unknown; sendMessage(chat: string, content: unknown, options: object): Promise<whatsapp.Message | undefined> };

/** Like the browser, the context shares no objects with Node. */
function page(fixture: Fixture = {}) {
  const context = createContext({});
  runInContext(pageCode(fixture), context);
  const client = new whatsapp.Client({}) as unknown as Sender;
  client.pupPage = {
    evaluate: async (operation: (...args: unknown[]) => unknown, ...args: unknown[]) => {
      const json = await runInContext(
        `(async () => JSON.stringify(await (${operation.toString()})(...${JSON.stringify(args)})))()`, context) as string | undefined;
      return json === undefined ? undefined : JSON.parse(json);
    },
  };
  return {
    send: (content: unknown = 'fixture text', options = {}) =>
      client.sendMessage(fixture.requested ?? chatId, content, { ...plain, ...options }),
    calls: () => {
      const { send, lookup } = runInContext('calls', context) as { send: number; lookup: number };
      return { send, lookup };
    },
  };
}

const facts = (sent: whatsapp.Message | undefined) => sent && [sent.fromMe, sent.to, sent.id._serialized, sent.ack];
const complete = [true, chatId, `true_${chatId}_3EB0FIXTURE_${own}`, 0];

test('a sent message that the page cannot look up still returns its ID, from one send', async () => {
  const { send, calls } = page();
  const sent = await send();
  assert.deepEqual(facts(sent), complete);
  assert.deepEqual(calls(), { send: 1, lookup: 0 });
});

test('a sent message returns only plain values', async () => {
  const sent = await page().send();
  assert.deepEqual(sent?.rawData, { id: { fromMe: true, _serialized: complete[2] }, to: chatId, ack: 0 });
});

test('a sent message names the chat its ACKs name, also when its ID names that chat differently', async () => {
  const phone = '4915@c.us';
  for (const [content, options] of [
    ['fixture text', {}],
    [new whatsapp.MessageMedia('application/pdf', 'AAAA', 'fixture.pdf'), { caption: 'fixture text', sendMediaAsDocument: true }],
  ] as const) {
    const split = page({ requested: phone, filed: phone, keyChat: '777@lid' });
    assert.deepEqual(facts(await split.send(content, options)), [true, phone, `true_777@lid_3EB0FIXTURE_${own}`, 0]);
    assert.deepEqual(split.calls(), { send: 1, lookup: 0 });
  }
  // A message that went to another chat names that one, so the leaf refuses it.
  const other = page({ requested: phone, filed: '777@lid' });
  assert.equal((await other.send())?.to, '777@lid');
  assert.deepEqual(other.calls(), { send: 1, lookup: 0 });
});

test('the lookup stays the fallback when the send call resolves to nothing', async () => {
  const known = page({ resolves: false, found: true });
  assert.deepEqual(facts(await known.send()), complete);
  assert.deepEqual(known.calls(), { send: 1, lookup: 1 });
  const lost = page({ resolves: false });
  assert.equal(await lost.send(), undefined);
  assert.deepEqual(lost.calls(), { send: 1, lookup: 1 });
});

test('in Chrome, a model field that cannot be copied loses no sent message, from one send', async () => {
  const chrome = [await puppeteer.executablePath(), '/usr/bin/google-chrome'].find(path => existsSync(path));
  assert(chrome, 'this test needs Chrome');
  // No profile, no debugging port, and every host name fails to resolve.
  const browser = await puppeteer.launch({
    executablePath: chrome, headless: true, pipe: true,
    args: ['--no-sandbox', '--disable-dev-shm-usage', '--host-resolver-rules=MAP * ~NOTFOUND'],
  });
  try {
    const attachment = new whatsapp.MessageMedia('application/pdf', 'AAAA', 'fixture.pdf');
    for (const model of ['complete', 'throws', 'deep'] as const) {
      for (const [content, options, seen] of [
        ['fixture text', {}, {}],
        ['fixture text', { quotedMessageId: 'quoted-id' }, { quoted: 'QUOTED' }],
        [attachment, { caption: 'fixture text', sendMediaAsDocument: true }, { media: 'KEY' }],
      ] as const) {
        const tab: Page = await browser.newPage();
        await tab.evaluate(pageCode({ model }));
        const client = new whatsapp.Client({}) as unknown as Sender;
        client.pupPage = tab;
        assert.deepEqual(facts(await client.sendMessage(chatId, content, { ...plain, ...options })), complete, model);
        assert.deepEqual(await tab.evaluate('calls'), { send: 1, lookup: 0, ...seen });
        await tab.close();
      }
    }
  } finally {
    await browser.close();
  }
});

test('a start leaves the light login page by dropping only the cookie that chose it', async t => {
  const full = 'https://web.whatsapp.com/';
  const { ChromeLauncher } = library('puppeteer') as { ChromeLauncher: { prototype: { launch(): Promise<unknown> } } };
  for (const [visits, last] of [
    [[full], full], [['login/', 'login/?x=1', full], full], [Array(12).fill('login/'), 'login/'],
  ] as const) {
    const pages = visits.map(path => path === full ? full : full + path);
    let loads = 0;
    const deleted: string[] = [];
    const page = {
      goto: async () => { loads += 1; },
      url: () => pages[loads - 1]!,
      setUserAgent: async () => {},
    };
    const launch = t.mock.method(ChromeLauncher.prototype, 'launch', async () => ({
      pages: async () => [page],
      cookies: async () => [{ name: 'wa_ul' }, { name: 'wa_lang_pref' }],
      deleteCookie: async (...cookies: { name: string }[]) => { deleted.push(...cookies.map(cookie => cookie.name)); },
    }));
    const client = new whatsapp.Client({ webVersionCache: { type: 'none' } }) as unknown as {
      initialize(): Promise<void>; inject(): Promise<void>; initWebVersionCache(): Promise<void>; _registerFramenavigatedHandler(): void;
    };
    const started: string[] = [];
    client.initWebVersionCache = async () => {};
    client._registerFramenavigatedHandler = () => {};
    client.inject = async () => { started.push(page.url()); };
    await client.initialize();
    launch.mock.restore();
    assert.deepEqual(started, [last === full ? full : full + last]);
    assert.equal(loads, last === full ? visits.length : 10);
    assert.deepEqual(deleted, Array(loads - 1).fill('wa_ul'));
  }
});

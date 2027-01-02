// Runs the installed library's own page code for group pictures in a real Chrome without network.
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import { test } from 'node:test';
import puppeteer from 'puppeteer';
import whatsapp from 'whatsapp-web.js';
import { browserImageDraws } from '../src/group-page.mjs';

const library = createRequire(createRequire(import.meta.url).resolve('whatsapp-web.js'));
const { LoadUtils } = createRequire(library.resolve('./src/Client.js'))('./util/Injected/Utils') as { LoadUtils: () => void };
const chatId = '100-200@g.us';
const svg = '<?xml version="1.0" encoding="UTF-8"?>\n<svg xmlns="http://www.w3.org/2000/svg" width="640" height="640" viewBox="0 0 640 640">'
  + '<rect width="640" height="640" fill="#061006"/><style>.inner{fill:#25d366}</style><text x="320" y="320" class="inner">ORKESTR</text></svg>';
const png = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==';

test('in Chrome, an SVG icon and a PNG reach WhatsApp as a 640 px and a 96 px JPEG, and a refusal sends nothing', async () => {
  const chrome = [await puppeteer.executablePath(), '/usr/bin/google-chrome'].find(path => existsSync(path));
  assert(chrome, 'this test needs Chrome');
  const browser = await puppeteer.launch({
    executablePath: chrome, headless: true, pipe: true,
    args: ['--no-sandbox', '--disable-dev-shm-usage', '--host-resolver-rules=MAP * ~NOTFOUND'],
  });
  try {
    const tab = await browser.newPage();
    await tab.evaluate(`{
      globalThis.sent = []; globalThis.allowed = true;
      const thumb = { canSet: () => allowed };
      const modules = {
        WAWebWidFactory: { createWid: id => id },
        WAWebCollections: { ProfilePicThumb: { get: () => thumb } },
        WAWebContactProfilePicThumbBridge: { sendSetPicture: async (id, ...images) => {
          const sizes = [];
          for (const src of images) { const image = new Image(); image.src = src; await image.decode(); sizes.push(image.width, image.height, src.slice(0, 23)); }
          sent.push([id, ...sizes]);
          return { status: 200 };
        } },
      };
      window.require = name => modules[name];
      (${LoadUtils.toString()})();
    }`);
    const group = Object.create((whatsapp as unknown as { GroupChat: { prototype: object } }).GroupChat.prototype) as whatsapp.GroupChat;
    Object.assign(group, { id: { _serialized: chatId }, client: { pupPage: tab } });
    const jpeg = 'data:image/jpeg;base64,';
    for (const [mime, data] of [['image/svg+xml', Buffer.from(svg).toString('base64')], ['image/png', png]] as const) {
      assert.equal(await tab.evaluate(browserImageDraws, `data:${mime};base64,${data}`), true);
      assert.equal(await group.setPicture(new whatsapp.MessageMedia(mime, data)), true);
      assert.deepEqual(await tab.evaluate('sent.pop()'), [chatId, 96, 96, jpeg, 640, 640, jpeg]);
    }
    assert.equal(await tab.evaluate(browserImageDraws, `data:image/png;base64,${png.slice(0, 48)}`), false);
    await tab.evaluate('allowed = false');
    assert.equal(await group.setPicture(new whatsapp.MessageMedia('image/png', png)), false);
    assert.deepEqual(await tab.evaluate('sent'), []);
  } finally {
    await browser.close();
  }
});

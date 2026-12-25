// Part of `npm run build`: fixes the pinned whatsapp-web.js in three places. In two a sent message
// can get lost, so that a delivered send looks failed. In one a start can hang. Exact files only;
// any other content stops the build. Remove the send patches once the library returns the sent
// message itself (wwebjs #201933).
import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';

const LIBRARY = new URL('./node_modules/whatsapp-web.js/src/', import.meta.url);
const PATCHES = [
  {
    // The page's send call already resolves to the message. Looking it up again can find nothing.
    file: 'util/Injected/Utils.js',
    before: 'cff56e15b20d81671341815cb097e4fe325885b7551cc7e9b04e4dc108e6088c',
    after: '033500d58d18a61fb0faf509cb7ab53c807b193359afd14e6d18bb59e31659ea',
    changes: [
      ['        await msgPromise;\n', '        const sentMsg = await msgPromise;\n'],
      [`        return window
            .require('WAWebCollections')
            .Msg.get(newMsgKey._serialized || newMsgKey.$1);
    };

    window.WWebJS.editMessage`, `        return (
            sentMsg ||
            window
                .require('WAWebCollections')
                .Msg.get(newMsgKey._serialized || newMsgKey.$1)
        );
    };

    window.WWebJS.editMessage`],
    ],
  },
  {
    // The library returns the whole message model. Chrome copies it only after this function has
    // returned, so one bad field in it fails the call although the message is out. That is the
    // likely, not proven, cause of the ProtocolError of 24 December 2026. The leaf reads only
    // these plain values. The chat is the message's `to`, which its ACKs name too. The ID can name
    // the same chat differently (phone number or @lid).
    file: 'Client.js',
    before: '38555755f0ca880acb7d0bcbeb85917e75c557d965513481259ddc2a8caeeed1',
    after: 'd8a7b7ad83d2281a8648ebb02690e0b97e742bcde3f708cca12bc38881530047',
    changes: [
      // The library asks for WhatsApp's socket module as soon as the page has a version. Some
      // milliseconds too early, that breaks the module for good and the start hangs. Wait until
      // the page has run the module by itself. After 10 seconds without that sign go on as
      // before, so that a change in WhatsApp's page cannot stop every start.
      [`                .waitForFunction('window.Debug?.VERSION != undefined', {
                    timeout: authTimeout,
                    signal: abort.signal,
                })
`, `                .waitForFunction(
                    () => {
                        if (window.Debug?.VERSION == undefined) return false;
                        window.orkestrVersionAt ??= Date.now();
                        if (Date.now() - window.orkestrVersionAt > 10000)
                            return true;
                        try {
                            return (
                                window.require('__debug').modulesMap
                                    .WAWebSocketModel.factoryFinished === true
                            );
                        } catch {
                            return false;
                        }
                    },
                    { timeout: authTimeout, signal: abort.signal },
                )
`],
      [`                    options,
                );
                return msg ? window.WWebJS.getMessageModel(msg) : undefined;
            },
            chatId,
            content,
            internalOptions,
`, `                    options,
                );
                if (!msg) return undefined;
                const { id, to, ack } = msg;
                return {
                    id: { fromMe: id.fromMe, _serialized: id._serialized || id.$1 },
                    to: typeof to === 'string' ? to : to?._serialized || to?.$1,
                    ack,
                };
            },
            chatId,
            content,
            internalOptions,
`],
    ],
  },
];

const sha256 = text => createHash('sha256').update(text).digest('hex');

for (const { file, before, after, changes } of PATCHES) {
  const path = new URL(file, LIBRARY);
  let text = readFileSync(path, 'utf8');
  if (sha256(text) === after) continue;
  if (sha256(text) !== before) throw new Error(`whatsapp-web.js ${file} is not the reviewed file`);
  for (const [from, to] of changes) {
    if (text.split(from).length !== 2) throw new Error(`whatsapp-web.js ${file}: patch does not apply once`);
    text = text.replace(from, () => to);
  }
  if (sha256(text) !== after) throw new Error(`whatsapp-web.js ${file}: unexpected patch result ${sha256(text)}`);
  writeFileSync(path, text);
}

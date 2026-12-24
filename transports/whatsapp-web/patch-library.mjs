// Part of `npm run build`: fixes two places in the pinned whatsapp-web.js where a sent message
// got lost, so that a delivered send looked failed. Exact files only; any other content stops
// the build. Remove a patch once the library returns the sent message itself (wwebjs #201933).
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
    // The message is out by now. If its conversion fails, the facts that identify it still count,
    // unless WhatsApp filed it under another chat ID (@lid): its ACK would not match this send.
    file: 'Client.js',
    before: '38555755f0ca880acb7d0bcbeb85917e75c557d965513481259ddc2a8caeeed1',
    after: 'de6f71f9ac227b97e98522e1b61336ee74f6ac4a7a1fc7139e65a20c00c76fa7',
    changes: [
      [`                    options,
                );
                return msg ? window.WWebJS.getMessageModel(msg) : undefined;
            },
            chatId,
            content,
            internalOptions,
`, `                    options,
                );
                try {
                    return msg ? window.WWebJS.getMessageModel(msg) : undefined;
                } catch {
                    const { fromMe, remote, _serialized, $1 } = msg.id;
                    if ((remote._serialized || remote.$1) !== chatId) return undefined;
                    return { id: { fromMe, _serialized: _serialized || $1 }, to: chatId, ack: msg.ack };
                }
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

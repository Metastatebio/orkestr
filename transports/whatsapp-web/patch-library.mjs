// Part of `npm run build`: fixes two places in the pinned whatsapp-web.js where a sent message
// can get lost, so that a delivered send looks failed. Exact files only; any other content stops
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
    // The library returns the whole message model. Chrome copies it only after this function has
    // returned, so one bad field in it fails the call although the message is out. That is the
    // likely, not proven, cause of the ProtocolError of 24 December 2026. The leaf reads only
    // these plain values. The chat is the one in the message's ID, because its ACKs name that chat;
    // like the library, take it as text or as an object.
    file: 'Client.js',
    before: '38555755f0ca880acb7d0bcbeb85917e75c557d965513481259ddc2a8caeeed1',
    after: '3cf81c005c2085ebdc6b98d156e372398bc20aa22a908bccb77f143478c11a73',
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
                if (!msg) return undefined;
                const { id, to, ack } = msg;
                const text = (wid) => typeof wid === 'string' ? wid : wid?._serialized || wid?.$1;
                return {
                    id: { fromMe: id.fromMe, _serialized: id._serialized || id.$1 },
                    to: text(id.remote) || text(to),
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

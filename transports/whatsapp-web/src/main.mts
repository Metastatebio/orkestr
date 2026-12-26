// Service entry: node dist/transports/whatsapp-web/src/main.mjs [pair]
// Without an argument it runs the leaf. `pair` only links the account's profile again.
// Reads the configuration path from ORKESTR_WA_LEAF_CONFIG and exits 0 after
// SIGTERM or SIGINT, 78 for configuration or pairing, and 75 otherwise.
import { EXIT_CONFIG, EXIT_TEMPFAIL, runLeaf } from './launcher.mjs';
import { runPairing } from './pairing.mjs';

const log = (line: string) => { process.stderr.write(`${line}\n`); };
for (const event of ['uncaughtException', 'unhandledRejection'] as const) {
  process.on(event, () => {
    log(`ALERT whatsapp_leaf exit reason=${event === 'uncaughtException' ? 'uncaught_exception' : 'unhandled_rejection'}`);
    process.exit(EXIT_TEMPFAIL);
  });
}
const shutdown = new AbortController();
for (const signal of ['SIGTERM', 'SIGINT'] as const) process.once(signal, () => shutdown.abort());
const mode = process.argv.slice(2).join(' ');
if (mode && mode !== 'pair') {
  log('ALERT whatsapp_leaf config_invalid field=argument reason=unknown_argument');
  process.exit(EXIT_CONFIG);
}
const run = mode ? runPairing : runLeaf;
process.exit(await run({ env: process.env, signal: shutdown.signal, log }));

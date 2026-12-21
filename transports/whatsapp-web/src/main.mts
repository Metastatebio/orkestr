// Service entry: node dist/transports/whatsapp-web/src/main.mjs
// Reads the configuration path from ORKESTR_WA_LEAF_CONFIG and exits 0 after
// SIGTERM or SIGINT, 78 for configuration or pairing, and 75 otherwise.
import { EXIT_TEMPFAIL, runLeaf } from './launcher.mjs';

const log = (line: string) => { process.stderr.write(`${line}\n`); };
for (const event of ['uncaughtException', 'unhandledRejection'] as const) {
  process.on(event, () => {
    log(`ALERT whatsapp_leaf exit reason=${event === 'uncaughtException' ? 'uncaught_exception' : 'unhandled_rejection'}`);
    process.exit(EXIT_TEMPFAIL);
  });
}
const shutdown = new AbortController();
for (const signal of ['SIGTERM', 'SIGINT'] as const) process.once(signal, () => shutdown.abort());
process.exit(await runLeaf({ env: process.env, signal: shutdown.signal, log }));

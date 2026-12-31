import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { pathToFileURL } from "node:url";

const checkout = process.argv[2];
assert(checkout, "Pass an isolated orkestr-v1-legacy checkout with the pinned dependencies installed.");
const git = (...args) => execFileSync("git", ["-C", checkout, ...args], { encoding: "utf8" }).trim();
const pinned = "72c390410cb35586a467bf7618a9abebec970ba9";
assert.equal(git("rev-parse", "v1-live-server-20261217^{commit}"), pinned);
assert.equal(git("rev-parse", "HEAD"), pinned);
assert.equal(git("status", "--porcelain", "--untracked-files=no"), "");
const source = relative => import(pathToFileURL(path.resolve(checkout, "server", relative)));
const { Client } = await source("node_modules/@modelcontextprotocol/sdk/dist/esm/client/index.js");
const { InMemoryTransport } = await source("node_modules/@modelcontextprotocol/sdk/dist/esm/inMemory.js");
const { createThreadBridgeMcpServer, threadBridgeToolDefinitions } =
    await source("packages/core/src/thread-bridge-mcp.js");
const env = { ORKESTR_CONNECTOR_FILES_CLI: new URL(import.meta.url).pathname };
async function compare(file, value) {
    const fixtures = new URL("../../apps/server/src/capability/mcp_oauth/bridge/", import.meta.url);
    const expected = await readFile(new URL(file, fixtures), "utf8");
    assert.equal(value.length, 12);
    assert.equal(JSON.stringify(value) + "\n", expected);
}
await compare("modern-tools.json", threadBridgeToolDefinitions(env));
const server = createThreadBridgeMcpServer({ principal: { scopes: [] }, env });
const client = new Client({ name: "schema-fixture", version: "1.0.0" });
const [local, remote] = InMemoryTransport.createLinkedPair();
try {
    await server.connect(remote);
    await client.connect(local);
    await compare("sdk-tools.json", (await client.listTools()).tools);
} finally {
    await client.close();
    await server.close();
}

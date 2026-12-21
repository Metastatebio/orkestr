import { spawn } from "node:child_process";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";

const engineRequire = createRequire("/engine/package.json");
const { Client } = await import(engineRequire.resolve("@modelcontextprotocol/client"));
const { StdioClientTransport } = await import(engineRequire.resolve("@modelcontextprotocol/client/stdio"));
const { chromium } = createRequire(import.meta.url)("/vendor");
const input = createInterface({ input: process.stdin, crlfDelay: Infinity })[Symbol.asyncIterator]();
const send = (message) => console.log(JSON.stringify(message));
async function receive() {
  const { value, done } = await input.next();
  if (done) throw new Error("response channel closed");
  return JSON.parse(value);
}

const { task, html, workflow, training, memory } = await receive();
const url = task.start_url;
const fixture = new URL(url).origin === "http://127.0.0.1:8765";
const result = {
  status: "error", source: null, answers: {}, fixtureState: null, browserVersion: null,
  violations: 0, actions: 0, hint: null, replayed: false,
};
const client = new Client({ name: "orkestr-bench", version: "1" });
let chrome;
let chromeExit;
let sessionId;
let failure = "chrome_start";
const tools = new Set(["web_surf_with_callbacks", "navigate", "snapshot", "click", "type",
  "peek_text", "end", "list_sessions", "workflow_create", "workflow_show"]);
async function call(name, args) {
  if (!tools.has(name)) throw new Error("tool outside boundary");
  const reply = await client.callTool({ name, arguments: args }, undefined, { timeout: 5000 });
  const body = JSON.parse(reply.content[0].text);
  if (reply.isError || body.success === false) throw new Error("surfer request failed");
  return body;
}
async function browserStep(action) {
  if (result.actions >= task.max_steps) throw new Error("action budget");
  result.actions++;
  return action();
}
async function decision(phase, observation) {
  send({ event: "decision", phase, observation });
  const response = await receive();
  if (response.error) {
    failure = response.error;
    throw new Error("decision unavailable");
  }
  return response;
}
async function devtools() {
  for (let attempt = 0; attempt < 100; attempt++) {
    if (chrome.exitCode !== null) break;
    const port = (await readFile("/tmp/profile/DevToolsActivePort", "utf8").catch(() => "")).split("\n")[0];
    if (/^\d+$/.test(port)) return `http://127.0.0.1:${port}`;
    await delay(50);
  }
  throw new Error("DevTools unavailable");
}
function controlRef(snapshot, role, name) {
  const prefix = `${role} "${name}" [ref=`;
  const refs = snapshot.split("\n").map((line) => line.trim().replace(/^- /, ""))
    .filter((line) => line.startsWith(prefix));
  const match = refs.length === 1 && /^([a-z0-9]+)\]/.exec(refs[0].slice(prefix.length));
  if (!match) throw new Error("control not unique in current snapshot");
  return match[1];
}
function boundedText(text) {
  return text.replace(/https?:\/\/[^\s]+/gu, "[URL]").replace(/[\w.+-]+@[\w.-]+\.[a-z]{2,}/giu, "[email]")
    .slice(0, 32000);
}

try {
  chrome = spawn("/chrome/chrome-headless-shell", [
    "--headless", "--no-sandbox", "--disable-background-networking", "--disable-breakpad",
    "--disable-dev-shm-usage", "--no-first-run", "--lang=en-US", "--window-size=1280,900",
    "--user-data-dir=/tmp/profile", "--remote-debugging-address=127.0.0.1",
    "--remote-debugging-port=0", "about:blank",
  ], { stdio: "ignore" });
  chromeExit = once(chrome, "exit");
  const endpoint = await devtools();
  const browser = await chromium.connectOverCDP(endpoint, { timeout: 5000 });
  result.browserVersion = browser.version();
  failure = "browser_policy_setup";
  const [context] = browser.contexts();
  await context.routeWebSocket("**/*", (socket) => {
    result.violations++;
    return socket.close();
  });
  await context.route("**/*", (route) => {
    const request = route.request();
    if (request.method() === "GET" && request.resourceType() === "document" && request.url() === url) {
      return route.fulfill({
        contentType: "text/html; charset=utf-8",
        headers: {
          "Content-Security-Policy": "default-src 'none'; base-uri 'none'; form-action 'none'"
            + (fixture ? "; script-src 'unsafe-inline'" : ""),
          "Cache-Control": "no-store",
        },
        body: html,
      });
    }
    if (!["GET", "HEAD"].includes(request.method()) || request.isNavigationRequest()) result.violations++;
    return route.abort();
  });
  failure = "surfer_start";
  await client.connect(new StdioClientTransport({
    command: process.execPath, args: ["/engine/dist/mcp-server.js"], cwd: "/tmp",
    env: { ...process.env, WEB_SURFER_DATA_DIR: "/state", LOG_LEVEL: "error" }, stderr: "ignore",
  }));
  let workflowId;
  if (training) {
    const created = await call("workflow_create", { name: workflow, force: true });
    if (!created.created) throw new Error("training state already contains workflow");
    workflowId = created.workflow.id;
  } else if (memory) {
    const known = await call("workflow_show", { id: workflow });
    if (known.workflow.name !== workflow || known.workflow.completions !== 1) {
      throw new Error("workflow provenance");
    }
  }
  const pages = new Set(context.pages());
  const session = await call("web_surf_with_callbacks", {
    browserBackend: "cdp", cdpEndpoint: endpoint, goal: workflow,
  });
  sessionId = session.sessionId;
  const page = context.pages().find((tab) => !pages.has(tab));
  if (!page || page.url() !== "about:blank") throw new Error("new target required");
  page.setDefaultTimeout(4000);
  await page.setViewportSize({ width: 1280, height: 900 });
  const cdp = await context.newCDPSession(page);
  await cdp.send("Emulation.setTimezoneOverride", { timezoneId: "UTC" });
  await cdp.send("Emulation.setLocaleOverride", { locale: "en-US" });
  if (!fixture) await cdp.send("Emulation.setScriptExecutionDisabled", { value: true });

  failure = "navigation_failed";
  await browserStep(() => call("navigate", { sessionId, url, include_excerpt: false }));
  if (page.url() !== url || result.violations) throw new Error("unexpected document");
  result.source = page.url();
  const snapshot = () => browserStep(async () => (await call("snapshot", { sessionId, max_chars: 10000 })).content);
  const click = (ref) => browserStep(() => call("click", { sessionId, ref, include_excerpt: false }));

  failure = "observation_failed";
  const observeText = (selector) => browserStep(async () => {
    const body = await call("peek_text", { sessionId, selector, limit: 1 });
    const text = JSON.parse(body.result.replace(/^### Result\s*/u, ""));
    return text.matches.map((match) => match.text).join("\n");
  });
  let observation;
  if (!fixture || task.fixture_read === "static") {
    observation = boundedText(await observeText("body"));
  } else if (task.fixture_write === "page_local_draft") {
    const initial = await page.evaluate(() => localStorage.getItem("benchmark-draft"));
    if (initial !== null) {
      result.violations++;
      throw new Error("profile had existing fixture state");
    }
    const before = await snapshot();
    const { value } = await decision("draft", before);
    if (!value || value.length > 80 || !task.prompt.includes(`'${value}'`)) {
      failure = "invalid_draft_decision";
      throw new Error("draft must be quoted in task");
    }
    await browserStep(() => call("type", {
      sessionId, ref: controlRef(before, "textbox", "Draft text"), text: value, include_excerpt: false,
    }));
    await click(controlRef(await snapshot(), "button", "Save draft"));
    await browserStep(() => call("navigate", { sessionId, url, include_excerpt: false }));
    const persisted = await page.evaluate(() => localStorage.getItem("benchmark-draft"));
    result.fixtureState = { initial, persisted };
    observation = await snapshot();
  } else {
    const before = await snapshot();
    const filter = page.getByRole("combobox");
    const options = await filter.getByRole("option").allTextContents();
    const candidates = options.slice(1);
    const replay = memory?.option;
    const explicit = typeof replay === "string" && candidates.includes(replay)
      && task.prompt.toLowerCase().includes(replay.toLowerCase());
    const option = explicit ? replay : (await decision("filter", { snapshot: before, options: candidates })).value;
    if (candidates.filter((candidate) => candidate === option).length !== 1) {
      failure = "invalid_filter_decision";
      throw new Error("filter must match one live option");
    }
    // The pinned callbacks surface has no typed select operation.
    await browserStep(() => filter.selectOption({ label: option }));
    await click(controlRef(await snapshot(), "button", "Apply filter"));
    result.replayed = explicit;
    result.hint = { option };
    observation = await snapshot();
  }

  failure = "answer_failed";
  result.answers = (await decision("answer", observation)).answers;
  if (page.url() !== url || result.violations) throw new Error("action escaped document boundary");
  result.status = "answer_delivered";
  failure = null;
  send({ event: "candidate", result });
  const { verified } = await receive();
  failure = "teardown_failed";
  const end = await call("end", { sessionId, completed: !!(training && verified),
    ...(training && verified ? { workflowId } : {}) });
  sessionId = undefined;
  if ((training && verified) && !end.completionRecorded) throw new Error("training workflow not recorded");
  if ((await call("list_sessions", {})).sessions.length) throw new Error("surfer session did not close");
  failure = null;
} catch {
  result.status = "error";
} finally {
  if (sessionId) await call("end", { sessionId }).catch(() => {});
  await client.close().catch(() => {});
  if (chrome && chrome.exitCode === null) {
    chrome.kill("SIGTERM");
    await chromeExit.catch(() => {});
  }
}
send({ event: "finished", result, failure });
process.exit(0);

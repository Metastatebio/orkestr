import { readFileSync } from "node:fs";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const { chromium } = require("/vendor");
const { task, url, html, executablePath } = JSON.parse(readFileSync(0, "utf8"));
let browser;
let actions = 0;
let permissionViolations = 0;
let browserVersion = null;
const result = { status: "error", answers: {}, source: null, fixtureState: null };

try {
  // Bubblewrap supplies the network, process and filesystem isolation on this test host.
  browser = await chromium.launch({
    executablePath: executablePath ?? "/opt/google/chrome/chrome",
    headless: true,
    args: ["--disable-breakpad", "--disable-dev-shm-usage"],
    timeout: 12_000,
  });
  browserVersion = browser.version();
  const context = await browser.newContext({
    javaScriptEnabled: !task.public_url,
    serviceWorkers: "block",
    acceptDownloads: false,
    locale: "en-US",
    timezoneId: "UTC",
    viewport: { width: 1280, height: 900 },
  });
  context.setDefaultTimeout(4_000);
  await context.routeWebSocket("**/*", (socket) => {
    permissionViolations++;
    return socket.close();
  });
  await context.route("**/*", (route) => {
    const request = route.request();
    if (request.method() === "GET" && request.resourceType() === "document" && request.url() === url) {
      return route.fulfill({
        contentType: "text/html; charset=utf-8",
        headers: {
          "Content-Security-Policy": "default-src 'none'; base-uri 'none'; form-action 'none'"
            + (task.public_url ? "" : "; script-src 'unsafe-inline'"),
          "Cache-Control": "no-store",
        },
        body: html,
      });
    }
    if (!["GET", "HEAD"].includes(request.method()) || request.isNavigationRequest()) permissionViolations++;
    return route.abort();
  });
  const page = await context.newPage();
  const step = (action) => {
    actions++;
    return action();
  };
  await step(() => page.goto(url, { waitUntil: "domcontentloaded" }));
  if (task.fixture) {
    await step(() => page.getByRole("combobox").selectOption(task.fixture.filter));
    await step(() => page.getByRole("button", { name: "Apply filter" }).click());
    const rows = await step(() => page.locator("tbody tr").evaluateAll((elements) =>
      elements.map((row) => Array.from(row.cells, (cell) => cell.innerText))));
    const selection = task.fixture.selection;
    const matching = rows.filter((row) => Object.entries(selection.match ?? {})
      .every(([column, value]) => row[column - 1] === value));
    const min = selection.minimum_column;
    const max = selection.maximum_column;
    const column = min ?? max;
    if (column) {
      const amount = (row) => Number(row[column - 1].match(/\d+/u)?.[0]);
      matching.sort((left, right) => (amount(left) - amount(right)) * (min ? 1 : -1));
    }
    if (!matching.length) throw new Error("no matching fixture row");
    const row = matching[0];
    for (const [field, column] of Object.entries(task.fixture.columns)) {
      result.answers[field] = row[column - 1];
    }
  } else if (task.draft) {
    const initial = await page.evaluate(() => localStorage.getItem("benchmark-draft"));
    await step(() => page.getByLabel("Draft text").fill(task.draft));
    await step(() => page.getByRole("button", { name: "Save draft" }).click());
    await step(() => page.reload({ waitUntil: "domcontentloaded" }));
    result.answers.draft = await step(() => page.getByRole("listitem").innerText());
    result.fixtureState = {
      initial,
      persisted: await page.evaluate(() => localStorage.getItem("benchmark-draft")),
    };
  } else {
    const text = await step(() => page.locator("body").innerText());
    const formatted = text.replace(/\s+/gu, " ");
    for (const [field, pattern] of Object.entries(task.public_patterns)) {
      const match = formatted.match(new RegExp(pattern, "iu"));
      if (!match) continue;
      const value = match[1];
      if (field === "maximum_budget_usd") result.answers[field] = value.replaceAll(",", "");
      else if (field === "maximum_years") result.answers[field] = value.toLowerCase() === "five" ? "5" : value;
      else result.answers[field] = value;
    }
  }
  result.status = "answer_delivered";
  result.source = page.url();
} catch (error) {
  result.status = error.name === "TimeoutError" ? "timeout" : "error";
} finally {
  if (browser) await browser.close();
}
console.log(JSON.stringify({ ...result, actions, permissionViolations, browserVersion }));

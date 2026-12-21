"use strict";

// Isolated Playwright fixtures only. "ui": ten stable rows (first two live,
// scrollable SSH log), "empty": no rows, "late": one gated listener.
// Disable Chromium focus emulation in the driver so switching tabs hides the page.
const assert = require("node:assert/strict");

async function polling(page, url, other, empty) {
  const requests = [];
  const record = (request) => {
    if (request.resourceType() === "fetch" || request.resourceType() === "xhr") {
      requests.push({ path: new URL(request.url()).pathname, at: performance.now() });
    }
  };
  const status = "/api/status";
  const interval = empty ? 5000 : 2000;
  await page.bringToFront();
  page.on("request", record);
  try {
    const start = performance.now();
    await page.goto(url);
    assert.equal(await page.locator("tbody").count(), empty ? 0 : 10);
    assert.equal(await page.evaluate(() => document.visibilityState), "visible");
    if (!empty) {
      // Simulate SSR omitting an ambiguous shortcut. A status tick must
      // still reach the next row without inventing a link on the first.
      await page.locator("tbody").first().locator(".open-service").evaluate((a) => a.remove());
      await page.locator(".status-text").nth(1).evaluate((node) => (node.textContent = "pending"));
    }
    const ticks = empty ? 2 : 3;
    await page.waitForTimeout(ticks * interval + 500);
    assert.deepEqual(requests.map((r) => r.path), Array(ticks).fill(status));
    const gaps = requests.map((r, i) =>
      Math.round(r.at - (i ? requests[i - 1].at : start)),
    );
    for (const gap of gaps) assert.ok(Math.abs(gap - interval) < 500, `${gap} ms`);
    if (empty) return { gaps };
    assert.equal(await page.locator("tbody").first().locator(".open-service").count(), 0);
    assert.match(await page.locator(".status-text").nth(1).innerText(), /Подключён/);

    const toggle = page.locator("[data-log-toggle]").first();
    const log = await toggle.getAttribute("href");
    await toggle.click();
    await page.locator(".log-output").waitFor();
    await other.bringToFront();
    await page.waitForFunction(() => document.hidden, null, { polling: 50 });
    requests.length = 0;
    await page.waitForTimeout(5300);
    assert.equal(await page.evaluate(() => document.visibilityState), "hidden");
    assert.deepEqual(requests, []);
    const resume = performance.now();
    await page.bringToFront();
    await page.waitForFunction(() => document.visibilityState === "visible");
    await page.waitForTimeout(interval + 500);
    const resumed = {};
    for (const path of [status, log]) {
      const times = requests
        .filter((r) => r.path === path)
        .map((r) => Math.round(r.at - resume));
      assert.equal(times.length, 2);
      assert.ok(times[0] < 500 && Math.abs(times[1] - times[0] - interval) < 500);
      resumed[path === status ? "status" : "log"] = times;
    }
    assert.equal(requests.length, 4);
    return { gaps, hiddenRequests: 0, resumed };
  } finally {
    page.off("request", record);
  }
}

async function recheck(page, url, releaseListener) {
  await page.goto(url);
  await page.locator(".status.starting").waitFor();
  const start = performance.now();
  await page.locator(".status.unconfirmed").waitFor({ timeout: 35000 });
  const elapsed = Math.round(performance.now() - start);
  assert.ok(elapsed > 27000, `${elapsed} ms`);
  assert.match(await page.locator(".status-text").innerText(), /Готовность не подтверждена/);
  assert.ok(await page.locator(".status-reason").innerText());
  assert.equal(await page.locator(".open-service").getAttribute("href"), null);
  await releaseListener();
  await page.locator("[data-recheck]").click();
  await page.waitForURL(/notice=rechecked/);
  await page.locator(".status.connected").waitFor();
  assert.equal(await page.locator("[data-recheck]").isVisible(), false);
  assert.ok(await page.locator(".open-service").getAttribute("href"));
  return { elapsed };
}

async function importDraft(page, url) {
  await page.goto(url + "/tunnels/new#import");
  await page.locator(".ssh-options summary").click();
  const fields = {
    name: 'Черновик <1> & "2"',
    local_bind: "",
    local_port: "70000", // Draft validation must not block parsing.
    ssh_host: "stage",
    ssh_user: "user",
    ssh_port: "2222",
    identity_file: "~/test key",
    remote_host: "::1",
    remote_port: "5432",
    command: "\nssh -L 38111:db:80 -L 38112:db:81 stage",
  };
  for (const [id, value] of Object.entries(fields)) {
    await page.locator("#" + id).fill(value);
  }
  await page.locator("#enabled").uncheck();
  await page.getByRole("button", { name: "Разобрать" }).click();
  await page.locator("#import [role=alert]").waitFor();
  for (const [id, value] of Object.entries(fields)) {
    assert.equal(await page.locator("#" + id).inputValue(), value, id);
  }
  assert.equal(await page.locator("#enabled").isChecked(), false);
  await page.locator("#command").fill("ssh -L [::1]:38111:db:80 user@stage");
  await page.getByRole("button", { name: "Разобрать" }).click();
  await page.locator(".alert.success").waitFor();
  assert.equal(await page.locator("#name").inputValue(), "stage:38111");
  assert.equal(await page.locator("[data-preview-local]").innerText(), "[::1]:38111");
}

async function logRefresh(page, url) {
  await page.goto(url);
  const toggle = page.locator("[data-log-toggle]").first();
  const log = url + (await toggle.getAttribute("href"));
  const output = page.locator(".log-output");
  const warning = page.locator("[data-log-warning]");
  const pause = page.locator("[data-pause-log]");
  const next = () => page.waitForResponse(log);
  const [first] = await Promise.all([next(), toggle.click()]);
  assert.equal(first.status(), 200);
  const etag = first.headers().etag;
  assert.ok(etag);
  const text = await output.textContent();
  await output.evaluate((node) => (node.scrollTop = 42));
  const checkLog = async () => {
    assert.equal(await output.textContent(), text);
    assert.equal(await output.evaluate((node) => node.scrollTop), 42);
  };
  for (const recovery of [304, 200]) {
    await page.route(log, (route) => route.fulfill({ status: 503 }), { times: 1 });
    assert.equal((await next()).status(), 503);
    await checkLog();
    await warning.waitFor({ timeout: 1500 });
    assert.match(await warning.innerText(), /устарел/);
    await pause.click();
    assert.equal(await pause.getAttribute("aria-pressed"), "true");
    const pausedRequests = [];
    const track = (request) => {
      if (request.url() === log || new URL(request.url()).pathname === "/api/status") {
        pausedRequests.push(new URL(request.url()).pathname);
      }
    };
    page.on("request", track);
    try {
      await page.waitForTimeout(2200);
      assert.deepEqual(pausedRequests, ["/api/status"]);
      assert.equal(await warning.isVisible(), true);
    } finally {
      page.off("request", track);
    }
    if (recovery === 200) {
      // Force a full response even though the fixture's log hasn't changed.
      await page.route(log, (route) => {
        const headers = route.request().headers();
        delete headers["if-none-match"];
        return route.continue({ headers });
      }, { times: 1 });
    }
    // A later automatic 304 must not mask a broken 200 recovery.
    const responses = [];
    const record = (r) => {
      if (r.url() === log) responses.push(r.status());
    };
    page.on("response", record);
    try {
      const [response] = await Promise.all([next(), pause.click()]);
      if (recovery === 304) {
        assert.equal(response.request().headers()["if-none-match"], etag);
      }
      await warning.waitFor({ state: "hidden", timeout: 1200 });
      assert.deepEqual(responses, [recovery]);
    } finally {
      page.off("response", record);
    }
    await checkLog();
  }
  // Pause with a refresh in flight. Its late error must not stale the log.
  await page.route(log, async (route) => {
    await pause.click();
    await route.fulfill({ status: 503 });
  }, { times: 1 });
  await page.waitForEvent("requestfailed", (r) => r.url() === log);
  assert.equal(await pause.getAttribute("aria-pressed"), "true");
  await checkLog();
  assert.equal(await warning.isVisible(), false);
  await toggle.click();
}

async function staleForms(page, url, other) {
  await page.goto(url);
  const row = page.locator("tbody").first();
  const edit = url + (await row.locator("a[href$='/edit']").getAttribute("href"));
  await Promise.all([page.goto(edit), other.goto(edit)]);
  const save = (tab) => tab.locator("[data-form] button[type=submit]").click();
  await page.locator("#name").fill("Новое имя");
  await save(page);
  await page.waitForURL(/notice=updated/);
  await other.locator("#remote_port").fill("9876");
  for (let attempt = 0; attempt < 2; attempt++) {
    const [response] = await Promise.all([
      other.waitForResponse((r) => r.request().method() === "POST"),
      save(other),
    ]);
    assert.equal(response.status(), 409);
    assert.equal(await other.locator("#remote_port").inputValue(), "9876");
  }
  await other.getByRole("link", { name: "Открыть актуальную версию" }).click();
  assert.equal(await other.locator("#name").inputValue(), "Новое имя");
  assert.notEqual(await other.locator("#remote_port").inputValue(), "9876");
  await row.locator("summary").click();
  await row.locator("[data-confirm] button").click();
  const dialog = page.locator("#confirm-dialog");
  await dialog.waitFor();
  await other.locator("#name").fill("После подтверждения");
  await save(other);
  await other.waitForURL(/notice=updated/);
  await page.bringToFront();
  await dialog.waitFor({ state: "hidden" });
  await page.getByText("После подтверждения", { exact: true }).waitFor();
}

async function staleActions(page, url, other) {
  // Keep the old DOM until submit, independently of navigation/poll timing.
  const status = "**/api/status?*";
  const hold = (route) => route.fulfill({ status: 304 });
  await page.route(status, hold);
  try {
    await Promise.all([page.goto(url), other.goto(url)]);
    const row = page.locator("tbody").nth(1);
    const id = await row.getAttribute("id");
    const current = other.locator("#" + id);
    const conflict = async (button) => {
      const [response] = await Promise.all([
        page.waitForResponse((r) => r.request().method() === "POST"),
        button.click(),
      ]);
      assert.equal(response.status(), 409);
      await page.getByText(/Проброс уже изменён/).waitFor();
    };
    await row.locator("summary").click();
    await row.locator("[data-confirm] button").click();
    await other.bringToFront();
    await current.locator(".switch").click();
    await other.waitForURL(/notice=disabled/);
    await page.bringToFront();
    await conflict(page.locator("#confirm-dialog [value=confirm]"));
    await other.reload();
    await current.locator(".status.disabled").waitFor();

    // Two tabs both send enabled=1. The second must not turn it off again.
    await page.goto(url);
    await other.bringToFront();
    await current.locator(".switch").click();
    await other.waitForURL(/notice=enabled/);
    await page.bringToFront();
    assert.equal(await row.locator(".switch").getAttribute("aria-pressed"), "false");
    assert.equal(await row.locator("[name=enabled]").inputValue(), "1");
    await conflict(row.locator(".switch"));
    await other.bringToFront();
    await other.reload();
    await current.locator(".status.connected").waitFor();
  } finally {
    await page.unroute(status, hold);
  }
}

module.exports = async ({ page, url, scenario = "ui", releaseListener }) => {
  const other = await page.context().newPage();
  const errors = [];
  let evidence;
  const record = (error) => errors.push(error);
  page.on("pageerror", record);
  other.on("pageerror", record);
  try {
    await page.bringToFront();
    if (scenario === "late") {
      evidence = await recheck(page, url, releaseListener);
    } else {
      assert.ok(["ui", "empty"].includes(scenario));
      evidence = await polling(page, url, other, scenario === "empty");
      if (scenario === "ui") {
        for (const check of [importDraft, logRefresh, staleForms, staleActions]) {
          await check(page, url, other);
        }
      }
    }
  } catch (error) {
    errors.push(error);
  } finally {
    page.off("pageerror", record);
    other.off("pageerror", record);
    await other.close();
  }
  if (errors.length) throw new AggregateError(errors, "Browser reliability checks");
  return evidence;
};

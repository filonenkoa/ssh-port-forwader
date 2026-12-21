"use strict";

const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { test } = require("node:test");
const { setImmediate: flush } = require("node:timers/promises");
const vm = require("node:vm");

const script = new vm.Script(readFileSync(require.resolve("../../assets/app.js"), "utf8"));
const statusUrl = "/api/status";
const logUrl = "/partials/tunnels/1/log";
const pageUrl = "http://localhost/";

function clock() {
  let now = 0;
  const timers = new Set();
  return {
    setTimeout(fn, delay) {
      const timer = { fn, at: now + delay };
      timers.add(timer);
      return timer;
    },
    clearTimeout: (timer) => timers.delete(timer),
    async advance(ms) {
      const end = now + ms;
      await flush();
      for (;;) {
        const next = [...timers].sort((a, b) => a.at - b.at)[0];
        if (!next || next.at > end) break;
        now = next.at;
        timers.delete(next);
        next.fn();
        await flush();
      }
      now = end;
    },
  };
}

// Each request waits for the test to supply headers. A stalled body stays
// pending independently of the headers, just like a streaming fetch response.
function network() {
  const requests = [];
  function fetch(url, { signal, headers }) {
    return new Promise((resolve, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason));
      requests.push({
        url, signal, headers,
        reply(status, body = null, config = "original", etag = '"good"') {
          const headers = { ETag: etag };
          if (config !== null) headers["X-Tunnel-Config"] = config;
          resolve(new Response(body, { status, headers }));
        },
        stallBody() {
          this.reply(200, new ReadableStream({
            start(controller) {
              signal.addEventListener("abort", () => controller.error(signal.reason));
            },
          }));
        },
      });
    });
  }
  return { fetch, calls: (url) => requests.filter((r) => r.url === url) };
}

// Start with an expanded log, or an empty dashboard about to gain a row.
function page({ empty = false } = {}) {
  const timers = clock();
  const { fetch, calls } = network();
  const events = {};
  const connection = { classList: { toggle(_, value) { connection.offline = value; } } };
  const notice = { hidden: true };
  const dashboard = {
    dataset: { statusUrl, session: "session" },
    querySelector: (selector) => ({
      "[data-updated]": connection,
      "[data-list-notice]": notice,
      ".summary": { querySelectorAll: () => [] },
    })[selector],
  };
  const warning = { hidden: true };
  const content = { innerHTML: "", querySelector: () => null };
  const row = { dataset: { config: "original" } };
  let paused = false;
  const panel = {
    dataset: { logUrl },
    isConnected: true,
    closest: (selector) => selector === "tbody" ? row : null,
    classList: { toggle: () => (paused = !paused) },
    querySelector: (selector) => ({
      "[data-log-warning]": warning,
      "[data-log-body]": content,
    })[selector],
  };
  const table = { hidden: empty, tBodies: empty ? [] : [row] };
  const list = {
    querySelector: (selector) => selector === "table" ? table : {},
    querySelectorAll: () => empty || paused ? [] : [panel],
  };
  const document = {
    hidden: false,
    querySelector: (selector) => selector === "[data-status-url]" ? dashboard : null,
    querySelectorAll: () => [],
    getElementById: (id) => id === "tunnel-list" ? list : null,
    addEventListener(name, fn) { events[name] = fn; },
  };
  script.runInNewContext({
    ...timers, fetch, document, AbortController, location: { href: pageUrl },
    window: { addEventListener() {} },
  });
  return {
    advance: timers.advance, calls, connection, notice, content, warning,
    visibility(hidden) {
      document.hidden = hidden;
      events.visibilitychange();
    },
    pause() {
      const button = {
        setAttribute() {},
        closest: (s) => ({ "[data-pause-log]": button, ".log-row": panel })[s],
      };
      events.click({ target: button });
    },
  };
}

for (const [status, config] of [[200, "edited"], [304, "edited"], [200, null]]) {
  test(`log ${status} with config ${config} cannot validate the original row`, async () => {
    const p = page();
    await p.advance(2000);
    p.calls(logUrl)[0].reply(200, "original log");
    // The next status request is still in flight when the edited log arrives.
    p.calls(statusUrl)[0].reply(304);
    await p.advance(2000);
    p.calls(logUrl)[1].reply(status, status === 304 ? null : "edited log", config, '"wrong"');
    await flush();
    assert.equal(p.content.innerHTML, "original log");
    assert.equal(p.warning.hidden, false);

    await p.advance(2000);
    const retry = p.calls(logUrl)[2];
    assert.equal(retry.headers["If-None-Match"], '"good"');
    retry.reply(304);
    await flush();
    assert.equal(p.warning.hidden, true);
    assert.equal(p.content.innerHTML, "original log");
  });
}

for (const stage of ["headers", "body"]) {
  test(`stalled dashboard and log ${stage} time out and retry independently`, async () => {
    const p = page();
    await p.advance(2000);
    p.calls(logUrl)[0].reply(200, "last good log");
    p.calls(statusUrl)[0].reply(304);
    await p.advance(2000);
    const status = p.calls(statusUrl)[1];
    if (stage === "body") status.stallBody();
    p.calls(logUrl)[1].reply(304);
    await p.advance(2000);
    const log = p.calls(logUrl)[2];
    if (stage === "body") log.stallBody();

    await p.advance(5999);
    assert.equal(p.calls(statusUrl).length, 2);
    assert.equal(p.calls(logUrl).length, 3);
    assert.equal(p.connection.offline, false);
    assert.equal(p.warning.hidden, true);
    await p.advance(1);
    assert.equal(status.signal.aborted, true);
    assert.equal(p.connection.offline, true);
    assert.equal(log.signal.aborted, false);
    assert.equal(p.warning.hidden, true);

    await p.advance(2000);
    p.calls(statusUrl)[2].reply(304);
    await flush();
    assert.equal(p.connection.offline, false);
    assert.equal(log.signal.aborted, true);
    assert.equal(p.warning.hidden, false);
    assert.equal(p.content.innerHTML, "last good log");

    await p.advance(2000);
    p.calls(logUrl)[3].reply(200, "fresh log");
    await flush();
    assert.equal(p.warning.hidden, true);
    assert.equal(p.content.innerHTML, "fresh log");
  });
}

test("the dashboard deadline includes the secondary markup fetch and its body", async () => {
  const p = page({ empty: true });
  await p.advance(8000); // Empty dashboard polls at 5s, then spends 3s on status.
  p.calls(statusUrl)[0].reply(200, JSON.stringify({
    session: "session", counts: { all: 1 }, rows: [{ id: 1, config: "new" }],
  }));
  await flush();
  const markup = p.calls(pageUrl)[0];
  markup.stallBody();
  await p.advance(5000);
  assert.equal(markup.signal.aborted, true);
  assert.equal(p.connection.offline, true);
  assert.match(p.notice.textContent, /Повторим/);
  await p.advance(2000);
  assert.equal(p.calls(statusUrl)[1].headers["If-None-Match"], undefined);
});

test("hide and pause cancel silently, then resume immediately", async () => {
  const p = page();
  await p.advance(2000);
  p.visibility(true);
  await p.advance(9000);
  assert.equal(p.calls(statusUrl)[0].signal.aborted, true);
  assert.equal(p.calls(logUrl)[0].signal.aborted, true);
  assert.equal(p.calls(statusUrl).length, 1);
  assert.equal(p.connection.offline, false);
  assert.equal(p.warning.hidden, true);
  p.visibility(false);
  p.calls(statusUrl)[1].reply(304);
  p.pause();
  await p.advance(9000);
  assert.equal(p.calls(logUrl)[1].signal.aborted, true);
  assert.equal(p.calls(logUrl).length, 2);
  assert.equal(p.warning.hidden, true);
  p.pause();
  p.calls(logUrl)[2].reply(200, "resumed");
  await flush();
  assert.equal(p.content.innerHTML, "resumed");
});

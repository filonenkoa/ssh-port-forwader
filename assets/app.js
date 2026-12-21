"use strict";

(function () {
  var POLL_MS = 2000;
  var REQUEST_TIMEOUT_MS = 8000;
  var SUCCESS_BANNER_MS = 6000;

  function all(selector, root) {
    return Array.prototype.slice.call(
      (root || document).querySelectorAll(selector),
    );
  }

  function closest(element, selector) {
    if (!element || !element.closest) {
      return null;
    }
    return element.closest(selector);
  }

  /* Service host in the header */

  var serviceHost = document.querySelector("[data-service-host]");
  if (serviceHost && window.location.host) {
    serviceHost.textContent = window.location.host;
  }

  /* Short status toast for copy feedback */

  var toastElement = null;
  var toastTimer = null;

  function toast(message) {
    if (!toastElement) {
      toastElement = document.createElement("div");
      toastElement.className = "toast";
      toastElement.setAttribute("role", "status");
      toastElement.setAttribute("aria-live", "polite");
      document.body.appendChild(toastElement);
    }
    toastElement.textContent = message;
    toastElement.classList.add("visible");
    window.clearTimeout(toastTimer);
    toastTimer = window.setTimeout(function () {
      toastElement.classList.remove("visible");
    }, 1800);
  }

  /* Clipboard with a fallback for older browsers */

  function legacyCopy(text) {
    var area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.className = "visually-hidden";
    document.body.appendChild(area);
    area.select();
    var ok = false;
    try {
      ok = document.execCommand("copy");
    } catch (error) {
      ok = false;
    }
    document.body.removeChild(area);
    return ok;
  }

  function copyText(text) {
    if (navigator.clipboard && window.isSecureContext) {
      return navigator.clipboard.writeText(text).catch(function () {
        return legacyCopy(text);
      });
    }
    return Promise.resolve(legacyCopy(text));
  }

  function copyWithFeedback(text) {
    if (!text) {
      toast("Нечего копировать");
      return;
    }
    copyText(text).then(function (result) {
      toast(result === false ? "Не удалось скопировать" : "Скопировано");
    });
  }

  /* Confirmation dialog */

  var dialog = document.getElementById("confirm-dialog");
  var pendingForm = null;

  document.addEventListener("submit", function (event) {
    var form = event.target;
    if (!(form instanceof HTMLFormElement)) {
      return;
    }
    var message = form.getAttribute("data-confirm");
    if (!message) {
      return;
    }
    if (!dialog || typeof dialog.showModal !== "function") {
      if (!window.confirm(message)) {
        event.preventDefault();
      }
      return;
    }

    event.preventDefault();
    pendingForm = form;
    var messageElement = dialog.querySelector("[data-confirm-message]");
    if (messageElement) {
      messageElement.textContent = message;
    }
    dialog.returnValue = "cancel";
    dialog.showModal();
  });

  if (dialog) {
    dialog.addEventListener("close", function () {
      var form = pendingForm;
      pendingForm = null;
      if (dialog.returnValue === "confirm" && form && form.isConnected) {
        form.submit();
      }
    });
  }

  /* Dismissible banners */

  function dismissBanner(banner) {
    if (banner) banner.remove();
  }

  all("[data-dismiss]").forEach(function (button) {
    button.addEventListener("click", function () {
      dismissBanner(
        closest(button, "[data-banner]") || closest(button, ".alert"),
      );
    });
  });

  all(".alert.success[data-banner]").forEach(function (banner) {
    window.setTimeout(function () {
      dismissBanner(banner);
    }, SUCCESS_BANNER_MS);
  });

  /* One visible dashboard clock. A 304 leaves the DOM and keyboard focus alone. */
  const dashboard = document.querySelector("[data-status-url]");
  const list = document.getElementById("tunnel-list");
  const table = list && list.querySelector("table");
  const pending = new Map();
  let pollTimer;

  function setText(element, value) {
    if (element && element.textContent !== String(value))
      element.textContent = value;
  }

  function cancelRequest(target) {
    const request = pending.get(target);
    if (request) {
      request.abort();
      pending.delete(target);
    }
  }

  function setConnection(ok) {
    const label = dashboard.querySelector("[data-updated]");
    setText(label, ok ? "Автообновление" : "Нет связи · повторяем");
    label.classList.toggle("offline", !ok);
  }

  async function refresh(target) {
    if (document.hidden || pending.has(target)) return;
    const request = new AbortController();
    pending.set(target, request);
    const isDashboard = target === dashboard;

    function fail() {
      // Hide, pause, and row removal already released this request.
      if (pending.get(target) !== request) return;
      cancelRequest(target);
      if (isDashboard) {
        setConnection(false);
        const notice = dashboard.querySelector("[data-list-notice]");
        if (!notice.hidden)
          setText(
            notice,
            "Не удалось загрузить изменённые строки. Повторим автоматически.",
          );
      } else {
        const placeholder = target.querySelector(".log-placeholder");
        if (placeholder) {
          setText(
            placeholder,
            "Не удалось загрузить журнал. Повторим автоматически.",
          );
        } else {
          target.querySelector("[data-log-warning]").hidden = false;
        }
      }
    }

    // One deadline covers headers, body reads and any missing row markup.
    const timeout = setTimeout(fail, REQUEST_TIMEOUT_MS);
    try {
      const response = await fetch(
        target.dataset.statusUrl || target.dataset.logUrl,
        {
          signal: request.signal,
          cache: "no-store",
          headers: target.etag ? { "If-None-Match": target.etag } : {},
        },
      );
      if (request.signal.aborted) return;
      // A log can race ahead of the dashboard after an edit, even on a 304.
      if (
        !isDashboard &&
        response.headers.get("X-Tunnel-Config") !==
          target.closest("tbody").dataset.config
      ) {
        return fail();
      }
      if (response.status !== 304) {
        if (!response.ok) throw new Error(String(response.status));
        if (isDashboard) {
          // A cancelled update must not validate a partially updated dashboard.
          target.etag = null;
          const snapshot = await response.json();
          if (request.signal.aborted) return;
          if (!(await updateDashboard(snapshot, request.signal))) return;
        } else {
          const html = await response.text();
          if (request.signal.aborted || !target.isConnected) return;
          renderLog(target, html);
        }
        if (!request.signal.aborted) target.etag = response.headers.get("ETag");
      }
      if (request.signal.aborted) return;
      if (isDashboard) setConnection(true);
      else target.querySelector("[data-log-warning]").hidden = true;
    } catch (error) {
      fail();
    } finally {
      clearTimeout(timeout);
      if (pending.get(target) === request) pending.delete(target);
    }
  }

  function removeRow(body) {
    const confirmingDelete = pendingForm && body.contains(pendingForm);
    const restoreFocus =
      confirmingDelete || body.contains(document.activeElement);
    if (confirmingDelete) {
      pendingForm = null;
      dialog.close("cancel");
      toast("Проброс в списке изменился. Удаление отменено.");
    }
    cancelRequest(body.querySelector(".log-row"));
    body.remove();
    if (restoreFocus) dashboard.querySelector("[aria-current='page']").focus();
  }

  // Only new or edited tunnels need server-rendered forms and addresses.
  async function loadMissingRows(missing, signal) {
    const response = await fetch(location.href, { signal, cache: "no-store" });
    if (!response.ok) throw new Error(String(response.status));
    const html = await response.text();
    if (signal.aborted) return;
    const fresh = new DOMParser().parseFromString(html, "text/html");
    for (const body of fresh.querySelectorAll("#tunnel-list tbody")) {
      const row = missing.get(body.id);
      if (row && body.dataset.config === row.config) {
        table.append(body);
        updateRow(body, row);
        missing.delete(body.id);
      }
    }
  }

  async function updateDashboard(snapshot, signal) {
    if (snapshot.session !== dashboard.dataset.session) {
      // The service restarted; even unchanged rows need fresh CSRF forms.
      location.reload();
      return false;
    }
    const summary = dashboard.querySelector(".summary");
    for (const label of summary.querySelectorAll("[data-count]")) {
      const key = label.dataset.count;
      const value = String(snapshot.counts[key]);
      setText(label, value);
      const attribute = key === "all" ? "total" : key;
      if (summary.dataset[attribute] !== value)
        summary.dataset[attribute] = value;
    }
    // Counts and cadence follow the snapshot, even if a replacement row's
    // markup is temporarily missing (for example during concurrent edits).
    const empty = snapshot.rows.length === 0;
    if (table.hidden !== empty) {
      table.hidden = empty;
      list.querySelector(".empty-state").hidden = !empty;
      clearTimeout(pollTimer);
      pollTimer = null;
      resumePolling(false);
    }
    const missing = new Map(
      snapshot.rows.map((row) => ["tunnel-" + row.id, row]),
    );
    for (const body of Array.from(table.tBodies)) {
      const row = missing.get(body.id);
      if (!row || row.config !== body.dataset.config) {
        removeRow(body);
      } else {
        updateRow(body, row);
        missing.delete(body.id);
      }
    }
    const notice = dashboard.querySelector("[data-list-notice]");
    const neededMarkup = missing.size > 0;
    if (neededMarkup) {
      notice.hidden = false;
      setText(notice, "Обновляем изменённые строки…");
      await loadMissingRows(missing, signal);
      if (signal.aborted) return false;
    }
    notice.hidden = missing.size === 0;

    snapshot.rows.forEach((row, index) => {
      const body = document.getElementById("tunnel-" + row.id);
      const at = table.tBodies[index] || null;
      if (body && body !== at) table.insertBefore(body, at);
    });
    setConnection(true);
    // The list GET may have raced a second mutation. Request a fresh snapshot
    // before installing the validator; the next steady-state poll can use 304.
    return !neededMarkup;
  }

  function updateRow(body, row) {
    const problem = row.state === "error" || row.state === "retrying";
    body.rows[0].classList.toggle("problem", problem);
    const badge = body.querySelector(".status");
    const className = "status " + row.state;
    if (badge.className !== className) badge.className = className;
    setText(badge.querySelector(".status-text"), row.label);
    setText(body.querySelector(".status-detail"), row.detail);
    setText(body.querySelector(".status-reason"), row.reason);
    setText(
      body.querySelector("[data-retry]"),
      problem ? "Повторить" : "Перезапустить",
    );
    setText(body.querySelector("[data-log-count-label]"), row.lines);
    const recheck = body.querySelector("[data-recheck]");
    const hideRecheck = row.state !== "unconfirmed";
    if (recheck && recheck.hidden !== hideRecheck) recheck.hidden = hideRecheck;
    const link = body.querySelector(".open-service");
    const hidden = row.state !== "connected";
    if (link && link.hidden !== hidden) {
      if (hidden) link.removeAttribute("href");
      else link.href = link.dataset.url;
      link.hidden = hidden;
    }
  }

  function renderLog(panel, html) {
    const body = panel.querySelector("[data-log-body]");
    const old = body.querySelector(".log-output");
    const top = old ? old.scrollTop : 0;
    const atBottom = !old || old.scrollHeight - top - old.clientHeight < 24;
    body.innerHTML = html;
    const output = body.querySelector(".log-output");
    if (output) output.scrollTop = atBottom ? output.scrollHeight : top;
  }

  function tick() {
    refresh(dashboard);
    for (const log of list.querySelectorAll(
      ".log-row:not([hidden]):not(.is-paused)",
    )) {
      refresh(log);
    }
  }

  function stopPolling() {
    clearTimeout(pollTimer);
    pollTimer = null;
    pending.forEach((_, target) => cancelRequest(target));
  }

  function resumePolling(immediate) {
    if (document.hidden || pollTimer) return;
    if (immediate) tick();
    // An empty view only needs the original, slower summary cadence.
    const interval = table.hidden ? 5000 : POLL_MS;
    pollTimer = setTimeout(function () {
      pollTimer = null;
      resumePolling(true);
    }, interval);
  }

  if (dashboard) {
    setConnection(true);
    resumePolling(false);
    document.addEventListener("visibilitychange", function () {
      if (document.hidden) stopPolling();
      else resumePolling(true);
    });
    window.addEventListener("pagehide", stopPolling);
    window.addEventListener("pageshow", () => resumePolling(true));
  }

  document.addEventListener("click", function (event) {
    const toggle = closest(event.target, "[data-log-toggle]");
    if (
      toggle &&
      !event.ctrlKey &&
      !event.metaKey &&
      !event.shiftKey &&
      !event.altKey
    ) {
      event.preventDefault();
      const panel = document.getElementById(
        toggle.getAttribute("aria-controls"),
      );
      const opening = panel.hidden;
      toggle.setAttribute("aria-expanded", String(opening));
      panel.hidden = !opening;
      if (opening) {
        panel.cells[0].append(
          document.getElementById("log-content").content.cloneNode(true),
        );
        refresh(panel);
      } else {
        cancelRequest(panel);
        panel.cells[0].replaceChildren();
        panel.classList.remove("is-paused");
        panel.etag = null;
      }
      return;
    }
    var pauseButton = closest(event.target, "[data-pause-log]");
    if (pauseButton) {
      const panel = closest(pauseButton, ".log-row");
      const paused = panel.classList.toggle("is-paused");
      pauseButton.setAttribute("aria-pressed", String(paused));
      setText(pauseButton, paused ? "Продолжить" : "Пауза");
      if (paused) cancelRequest(panel);
      else refresh(panel);
      return;
    }

    var copyLogButton = closest(event.target, "[data-copy-log]");
    if (copyLogButton) {
      var copyPanel = closest(copyLogButton, ".log-row");
      if (copyPanel) {
        var output = copyPanel.querySelector(".log-output");
        var error = copyPanel.querySelector(".log-error");
        var text = output
          ? output.textContent.trim()
          : error
            ? error.textContent.trim()
            : "";
        copyWithFeedback(text);
      }
      return;
    }

    var copyButton = closest(event.target, "[data-copy]");
    if (copyButton) {
      copyWithFeedback(copyButton.getAttribute("data-copy"));
      return;
    }

    all("details.menu[open]").forEach(function (menu) {
      if (!menu.contains(event.target)) {
        menu.removeAttribute("open");
      }
    });
  });

  document.addEventListener("keydown", function (event) {
    if (event.key !== "Escape") {
      return;
    }
    all("details.menu[open]").forEach(function (menu) {
      if (menu.contains(document.activeElement))
        menu.querySelector("summary").focus();
      menu.removeAttribute("open");
    });
  });

  /* Live form preview */

  var previewLocal = document.querySelector("[data-preview-local]");
  var previewSsh = document.querySelector("[data-preview-ssh]");
  var previewRemote = document.querySelector("[data-preview-remote]");
  var form = document.querySelector("form[data-form]");

  const importForm = document.querySelector("form[data-import]");
  if (importForm && form) {
    importForm.addEventListener("formdata", function (event) {
      // Include even incomplete drafts without submitting or validating them.
      for (const [name, value] of new FormData(form)) {
        if (name !== "csrf" && name !== "version") {
          event.formData.set("draft_" + name, value);
        }
      }
    });
  }

  function compactHost(host, port) {
    var value = host || "…";
    if (value.indexOf(":") !== -1 && value.charAt(0) !== "[") {
      value = "[" + value + "]";
    }
    return value + ":" + (port || "…");
  }

  function updatePreview() {
    if (!form || !previewLocal || !previewSsh || !previewRemote) {
      return;
    }
    var field = function (id) {
      var element = document.getElementById(id);
      return element ? element.value.trim() : "";
    };

    previewLocal.textContent = compactHost(
      field("local_bind") || "127.0.0.1",
      field("local_port"),
    );

    var sshUser = field("ssh_user");
    var sshHost = field("ssh_host");
    var sshPort = field("ssh_port");
    previewSsh.textContent = sshHost
      ? (sshUser ? sshUser + "@" : "") +
        (sshPort ? compactHost(sshHost, sshPort) : sshHost)
      : "—";

    previewRemote.textContent = compactHost(
      field("remote_host") || "127.0.0.1",
      field("remote_port"),
    );
  }

  if (form) {
    form.addEventListener(
      "invalid",
      function (event) {
        const options = closest(event.target, "details");
        if (options) options.open = true;
      },
      true,
    );
    form.addEventListener("input", updatePreview);
    form.addEventListener("change", updatePreview);
    updatePreview();

    form.addEventListener("submit", function () {
      var submit = form.querySelector("button[type='submit']");
      if (submit) {
        submit.disabled = true;
        submit.textContent = "Сохраняем…";
      }
    });
  }

  window.addEventListener("pageshow", function () {
    if (!form) {
      return;
    }
    var submit = form.querySelector("button[type='submit']");
    if (submit) {
      submit.disabled = false;
      submit.textContent =
        submit.getAttribute("data-submit-label") || "Сохранить";
    }
  });

  /* Focus management: import panel and first invalid field */

  var firstInvalid = document.querySelector("[aria-invalid='true']");
  if (firstInvalid) {
    firstInvalid.focus();
  }

  function focusImport() {
    var panel = document.getElementById("import");
    if (!panel) {
      return;
    }
    panel.open = true;
    var command = document.getElementById("command");
    if (command) {
      command.focus();
    }
    panel.scrollIntoView({ block: "start" });
  }

  var importPanel = document.getElementById("import");
  if (importPanel) {
    var importError = importPanel.querySelector(".alert.error");
    var onImportRoute =
      window.location.pathname.replace(/\/+$/, "") === "/tunnels/import";

    if (importError) {
      focusImport();
    } else if (window.location.hash === "#import") {
      window.setTimeout(focusImport, 0);
    } else if (onImportRoute && !firstInvalid) {
      var nameField = document.getElementById("name");
      if (nameField) {
        nameField.focus();
      }
    }

    window.addEventListener("hashchange", function () {
      if (window.location.hash === "#import") {
        focusImport();
      }
    });
  }
})();

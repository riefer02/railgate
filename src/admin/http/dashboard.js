/* Generated from web/src by `just js-build`; do not edit. */
"use strict";
(() => {
  var __defProp = Object.defineProperty;
  var __defNormalProp = (obj, key, value) => key in obj ? __defProp(obj, key, { enumerable: true, configurable: true, writable: true, value }) : obj[key] = value;
  var __publicField = (obj, key, value) => __defNormalProp(obj, typeof key !== "symbol" ? key + "" : key, value);

  // src/gateway/logic.ts
  var STATUS_LABEL = {
    ok: "Healthy",
    degraded: "Degraded",
    critical: "Unhealthy",
    disabled: "Off"
  };
  var TITLE = {
    ok: "All systems healthy",
    degraded: "System degraded",
    critical: "System unhealthy"
  };
  function rank(status) {
    if (status === "critical") return 2;
    if (status === "degraded") return 1;
    return 0;
  }
  function heroCopy(status, summary) {
    const { healthy, degraded, critical } = summary;
    const checked = healthy + degraded + critical;
    if (status === "critical") {
      const criticalVerb = critical === 1 ? "is" : "are";
      const degradedPart = degraded > 0 ? `, ${degraded} ${degraded === 1 ? "is" : "are"} degraded` : "";
      return {
        title: TITLE.critical,
        detail: `${critical} of ${checked} systems ${criticalVerb} critical${degradedPart}.`
      };
    }
    if (status === "degraded") {
      return {
        title: TITLE.degraded,
        detail: `${degraded} of ${checked} systems ${degraded === 1 ? "is" : "are"} degraded.`
      };
    }
    return {
      title: TITLE.ok,
      detail: `All ${checked} systems are healthy. No action needed.`
    };
  }
  function errorRatio(vitals) {
    if (vitals.requests <= 0) return 0;
    return vitals.server_errors / vitals.requests;
  }
  function formatWindow(seconds) {
    if (seconds === null) return "since start";
    if (seconds < 60) return `${seconds}s`;
    if (seconds < 3600) return `${Math.floor(seconds / 60)}m`;
    return `${Math.floor(seconds / 3600)}h`;
  }
  function errorTone(ratio) {
    if (ratio > 0.05) return "critical";
    if (ratio > 0.01) return "degraded";
    return null;
  }
  function visibleChecks(checks) {
    return checks.filter((check) => check.status !== "disabled");
  }
  function attentionChecks(checks) {
    return checks.filter(
      (check) => check.status === "critical" || check.status === "degraded"
    ).sort((left, right) => rank(right.status) - rank(left.status));
  }
  function trafficStats(traffic) {
    const values = [];
    if (traffic.requests_total > 0) {
      values.push(
        ["p50", formatMs(traffic.latency_ms.p50)],
        ["p95", formatMs(traffic.latency_ms.p95)],
        ["p99", formatMs(traffic.latency_ms.p99)]
      );
    }
    values.push(
      ["4xx", formatNumber(traffic.client_errors_total)],
      ["429", formatNumber(traffic.rate_limited_total)],
      ["Auth failures", formatNumber(traffic.auth_failures_total)],
      ["Retries", formatNumber(traffic.retries_total)],
      ["Upstream 5xx", formatNumber(traffic.upstream_failures_total)]
    );
    return values;
  }
  function seriesRates(series) {
    return series.map((point) => ({
      at: -point.seconds_ago,
      value: point.requests / Math.max(point.seconds, 1)
    }));
  }
  function chartGeometry(rates, width = 600, height = 140, padding = 8) {
    if (rates.length < 2) return null;
    const peak = Math.max(...rates.map((point) => point.value));
    if (!(peak > 0)) return null;
    const max = Math.max(1, peak);
    const oldest = Math.min(...rates.map((point) => point.at));
    const newest = Math.max(...rates.map((point) => point.at));
    const span2 = newest - oldest;
    if (span2 <= 0) return null;
    const coordinates = rates.map((point) => [
      padding + (point.at - oldest) / span2 * (width - padding * 2),
      height - padding - point.value / max * (height - padding * 2)
    ]);
    const line = coordinates.map(
      ([x, y], index) => `${index === 0 ? "M" : "L"}${x.toFixed(1)} ${y.toFixed(1)}`
    ).join(" ");
    const first = coordinates[0];
    const last = coordinates[coordinates.length - 1];
    if (!first || !last) return null;
    const area = `${line} L${last[0].toFixed(1)} ${height - padding} L${first[0].toFixed(1)} ${height - padding} Z`;
    return { line, area, peak };
  }
  function formatNumber(value) {
    if (value === null || value === void 0) return "—";
    if (!Number.isFinite(value)) return "—";
    return new Intl.NumberFormat("en-US", {
      maximumFractionDigits: 0
    }).format(value);
  }
  function formatMs(value) {
    if (value === null || value === void 0) return "—";
    if (!Number.isFinite(value)) return "—";
    return `${value.toFixed(1)} ms`;
  }
  function formatUptime(seconds) {
    const total = Math.max(0, seconds || 0);
    const days = Math.floor(total / 86400);
    const hours = Math.floor(total % 86400 / 3600);
    const minutes = Math.floor(total % 3600 / 60);
    if (days > 0) return `${days}d ${hours}h`;
    if (hours > 0) return `${hours}h ${minutes}m`;
    if (minutes > 0) return `${minutes}m`;
    return `${Math.floor(total)}s`;
  }

  // src/shared/dom.ts
  function byId(id) {
    const element = document.getElementById(id);
    if (!element) throw new Error(`page markup is missing #${id}`);
    return element;
  }
  function setText(element, text) {
    if (element.textContent !== text) element.textContent = text;
  }
  function span(className, text) {
    const element = document.createElement("span");
    element.className = className;
    if (text !== void 0) element.textContent = text;
    return element;
  }
  var HttpError = class extends Error {
    constructor(message, status) {
      super(message);
      __publicField(this, "status");
      this.name = "HttpError";
      this.status = status;
    }
  };

  // src/gateway/dashboard.ts
  var POLL_MS = 5e3;
  var STALE_MS = 15e3;
  var SVG_NS = "http://www.w3.org/2000/svg";
  var state = {
    token: "",
    snapshot: null,
    generation: 0,
    timer: null,
    paused: false,
    expanded: null,
    rows: /* @__PURE__ */ new Map(),
    loadedAt: null,
    lastError: null,
    attentionSignature: null
  };
  function setTone(element, tone) {
    if (tone) {
      element.dataset.tone = tone;
    } else {
      delete element.dataset.tone;
    }
  }
  function setNotice(message, tone = "degraded") {
    const notice = byId("notice");
    if (!message) {
      notice.hidden = true;
      notice.textContent = "";
      delete notice.dataset.tone;
      return;
    }
    notice.hidden = false;
    notice.textContent = message;
    notice.dataset.tone = tone;
  }
  function setBusy(busy) {
    const connected = Boolean(state.token);
    byId("connect-button").disabled = busy;
    byId("refresh").disabled = busy || !connected;
    byId("pause").disabled = busy || !connected;
    byId("copy").disabled = busy || !state.snapshot;
    byId("copy-link").disabled = busy || !state.snapshot;
  }
  function isErrorEnvelope(value) {
    if (typeof value !== "object" || value === null || !("error" in value)) {
      return false;
    }
    const error = value.error;
    return typeof error === "object" && error !== null;
  }
  async function api(path) {
    const response = await fetch(path, {
      headers: {
        authorization: `Bearer ${state.token}`,
        accept: "application/json"
      },
      cache: "no-store",
      redirect: "error",
      // A blackholed admin listener must surface as a failed refresh, not as a
      // console that stays disabled forever.
      signal: AbortSignal.timeout(1e4)
    });
    let body;
    try {
      body = await response.json();
    } catch {
      body = null;
    }
    if (!response.ok) {
      const message = isErrorEnvelope(body) ? body.error.message || `Request failed (${response.status})` : `Request failed (${response.status})`;
      throw new HttpError(message, response.status);
    }
    return body;
  }
  function schedule() {
    if (state.timer !== null) clearTimeout(state.timer);
    if (state.token && !state.paused && !document.hidden) {
      state.timer = setTimeout(() => {
        void load();
      }, POLL_MS);
    }
  }
  async function load() {
    if (!state.token) return;
    if (state.timer !== null) clearTimeout(state.timer);
    setBusy(true);
    const generation = state.generation;
    try {
      const data = await api("/v1/system/health");
      if (generation !== state.generation) return;
      state.lastError = null;
      apply(data);
      setNotice("");
    } catch (error) {
      if (generation !== state.generation) return;
      if (error instanceof HttpError && error.status === 401) {
        forget("The token was rejected. Enter a token with config:read.");
        return;
      }
      if (error instanceof HttpError && error.status === 403) {
        if (!state.snapshot) {
          forget("This token lacks config:read. Enter a token with that scope.");
          return;
        }
        state.paused = true;
        byId("pause").textContent = "Resume";
        setNotice(
          "This token lacks config:read. Refresh paused; use Change token to enter a permitted token.",
          "critical"
        );
        tickFreshness();
        return;
      }
      state.lastError = error instanceof Error ? error.message : String(error);
      setNotice(
        `Refresh failed: ${state.lastError}. Showing the last good snapshot.`,
        "degraded"
      );
      tickFreshness();
    } finally {
      if (generation === state.generation) {
        setBusy(false);
        schedule();
      }
    }
  }
  function apply(data) {
    state.snapshot = data;
    state.loadedAt = Date.now();
    showConnected();
    renderMeta(data);
    renderHero(data);
    renderVitals(data.vitals);
    renderAttention(data.checks);
    renderSystems(data.checks);
    const target = location.hash.slice(1);
    if (target && state.expanded === null && state.rows.has(target)) {
      openSystem(target, false);
    }
    renderInventory(data.inventory);
    renderLinks(data.links);
    renderRuntimeHint(data.checks);
    tickFreshness();
    if (state.expanded === "traffic") drawCurrentChart();
  }
  function showConnected() {
    byId("connect").hidden = true;
    byId("forget").hidden = false;
    byId("vitals").hidden = false;
    byId("systems-section").hidden = false;
  }
  function setTitle(status) {
    document.title = status === "waiting" ? "System health · gateway" : `${TITLE[status]} · gateway`;
  }
  function setFavicon(status) {
    const color = status === "ok" ? "#067647" : status === "degraded" ? "#b54708" : status === "critical" ? "#b42318" : "#475467";
    const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><circle cx="16" cy="16" r="12" fill="${color}"/></svg>`;
    let link = document.querySelector('link[rel="icon"]');
    if (!link) {
      link = document.createElement("link");
      link.rel = "icon";
      document.head.append(link);
    }
    link.href = `data:image/svg+xml,${encodeURIComponent(svg)}`;
  }
  function renderMeta(data) {
    byId("environment").textContent = data.replica.environment;
    byId("source").textContent = `${data.source} · ${formatWindow(data.vitals.window_seconds)}`;
    byId("version").textContent = `v${data.replica.version}`;
    byId("uptime").textContent = `up ${formatUptime(data.replica.uptime_seconds)}`;
  }
  function renderHero(data) {
    const copy = heroCopy(data.status, data.summary);
    const checked = data.summary.healthy + data.summary.degraded + data.summary.critical;
    byId("hero").dataset.status = data.status;
    setTitle(data.status);
    setFavicon(data.status);
    setText(byId("verdict"), copy.title);
    setText(byId("verdict-detail"), copy.detail);
    setText(
      byId("systems-count"),
      `${checked} system${checked === 1 ? "" : "s"}`
    );
  }
  function renderVitals(vitals) {
    const requests = vitals.requests || 0;
    const ratio = errorRatio(vitals);
    const scope = vitals.window_seconds === null ? formatWindow(null) : `last ${formatWindow(vitals.window_seconds)}`;
    const errorsBox = byId("vital-errors-box");
    setText(
      byId("vital-errors"),
      requests > 0 ? `${(ratio * 100).toFixed(2)}%` : "—"
    );
    setText(
      byId("vital-errors-note"),
      requests > 0 ? scope : "no traffic yet"
    );
    setTone(errorsBox, errorTone(ratio));
    setText(byId("vital-p99"), formatMs(vitals.p99_ms));
    setText(
      byId("vital-p99-note"),
      requests > 0 ? scope : "no traffic yet"
    );
    setText(byId("vital-requests"), formatNumber(requests));
    const circuitsBox = byId("vital-circuits-box");
    setText(
      byId("vital-circuits"),
      formatNumber(vitals.open_circuits)
    );
    setTone(circuitsBox, vitals.open_circuits > 0 ? "critical" : null);
  }
  function renderAttention(checks) {
    const section = byId("attention");
    const list = byId("attention-list");
    const items = attentionChecks(checks);
    const signature = JSON.stringify(
      items.map((check) => [check.id, check.status, check.summary])
    );
    if (signature === state.attentionSignature) return;
    state.attentionSignature = signature;
    list.replaceChildren();
    section.hidden = items.length === 0;
    section.dataset.tone = items.some((check) => check.status === "critical") ? "critical" : "degraded";
    for (const check of items) {
      const item = document.createElement("li");
      const button = document.createElement("button");
      button.type = "button";
      button.dataset.status = check.status;
      button.append(
        span("status-dot"),
        span("attention-title", check.title),
        span("attention-summary", check.summary),
        span("attention-action", "View")
      );
      button.addEventListener("click", () => openSystem(check.id, true));
      item.append(button);
      list.append(item);
    }
  }
  function renderSystems(checks) {
    const visible = visibleChecks(checks);
    const seen = /* @__PURE__ */ new Set();
    for (const check of visible) {
      seen.add(check.id);
      upsertRow(check);
    }
    for (const [id, row] of state.rows) {
      if (!seen.has(id)) {
        row.li.remove();
        state.rows.delete(id);
        if (state.expanded === id) state.expanded = null;
      }
    }
    if (state.expanded && !seen.has(state.expanded)) {
      state.expanded = null;
    }
    byId("systems-section").hidden = visible.length === 0;
  }
  function upsertRow(check) {
    let row = state.rows.get(check.id);
    if (!row) {
      const li = document.createElement("li");
      li.className = "system";
      li.dataset.id = check.id;
      const button = document.createElement("button");
      button.type = "button";
      button.className = "system-row";
      button.id = `system-${check.id}`;
      button.setAttribute("aria-controls", `detail-${check.id}`);
      button.setAttribute("aria-expanded", "false");
      const dot = span("status-dot");
      dot.setAttribute("aria-hidden", "true");
      const name = span("system-name");
      const summary = span("system-summary");
      const stateLabel = span("system-state");
      const chevron = span("chevron");
      chevron.setAttribute("aria-hidden", "true");
      button.append(dot, name, summary, stateLabel, chevron);
      const detail = document.createElement("div");
      detail.className = "system-detail";
      detail.id = `detail-${check.id}`;
      detail.hidden = true;
      detail.setAttribute("role", "region");
      detail.setAttribute("aria-labelledby", button.id);
      button.addEventListener("click", () => toggleSystem(check.id));
      li.append(button, detail);
      byId("systems").append(li);
      row = { li, button, name, summary, stateLabel, detail, signature: null };
      state.rows.set(check.id, row);
    }
    const label = STATUS_LABEL[check.status] ?? check.status;
    row.li.dataset.status = check.status;
    setText(row.name, check.title);
    setText(row.summary, check.summary);
    setText(row.stateLabel, label);
    const expanded = state.expanded === check.id;
    row.button.setAttribute("aria-expanded", String(expanded));
    row.detail.hidden = !expanded;
    const signature = JSON.stringify(check);
    if (expanded && row.signature !== signature) {
      renderDetail(row, check);
      row.signature = signature;
    } else if (!expanded) {
      row.detail.replaceChildren();
      row.signature = null;
    }
  }
  function toggleSystem(id) {
    const check = findCheck(id);
    if (!check) return;
    state.expanded = state.expanded === id ? null : id;
    refreshExpandedState();
    syncHash(state.expanded);
    if (state.expanded === id) {
      focusRow(id);
      if (id === "traffic") drawCurrentChart();
    }
  }
  function openSystem(id, scroll) {
    if (!state.rows.has(id)) return;
    state.expanded = id;
    refreshExpandedState();
    syncHash(id);
    focusRow(id);
    if (scroll) {
      const behavior = reduceMotion() ? "auto" : "smooth";
      state.rows.get(id)?.li.scrollIntoView({ block: "nearest", behavior });
    }
    if (id === "traffic") drawCurrentChart();
  }
  function syncHash(id) {
    const url = id ? `${location.pathname}${location.search}#${id}` : `${location.pathname}${location.search}`;
    history.replaceState(null, "", url);
  }
  function focusRow(id) {
    state.rows.get(id)?.button.focus({ preventScroll: true });
  }
  function refreshExpandedState() {
    for (const [id, row] of state.rows) {
      const check = findCheck(id);
      const expanded = state.expanded === id;
      row.button.setAttribute("aria-expanded", String(expanded));
      row.detail.hidden = !expanded;
      if (expanded && check) {
        renderDetail(row, check);
        row.signature = JSON.stringify(check);
      } else if (!expanded) {
        row.detail.replaceChildren();
        row.signature = null;
      }
    }
  }
  function renderDetail(row, check) {
    row.detail.replaceChildren();
    const facts = document.createElement("dl");
    facts.className = "facts";
    for (const fact of check.facts) appendFact(facts, fact);
    row.detail.append(facts);
    if (check.note) {
      const note = document.createElement("p");
      note.className = "detail-note";
      note.textContent = check.note;
      row.detail.append(note);
    }
    if (check.id === "traffic" && state.snapshot) {
      row.detail.append(trafficExtra(state.snapshot.traffic));
      drawCurrentChart();
    }
  }
  function appendFact(facts, fact) {
    const term = document.createElement("dt");
    term.textContent = fact.label;
    const value = document.createElement("dd");
    value.textContent = fact.value;
    if (fact.tone) value.dataset.tone = fact.tone;
    facts.append(term, value);
  }
  function trafficExtra(traffic) {
    const extra = document.createElement("div");
    extra.className = "traffic-extra";
    const stats = document.createElement("div");
    stats.className = "traffic-stats";
    for (const [label, value] of trafficStats(traffic)) {
      const item = document.createElement("span");
      item.append(`${label} `);
      const strong = document.createElement("strong");
      strong.textContent = value;
      item.append(strong);
      stats.append(item);
    }
    const chart = document.createElement("div");
    chart.className = "chart";
    const svg = svgElement("svg");
    svg.id = "chart";
    svg.setAttribute("viewBox", "0 0 600 140");
    svg.setAttribute("role", "img");
    svg.setAttribute(
      "aria-label",
      "Requests per second over the server's five-minute window"
    );
    const empty = document.createElement("p");
    empty.id = "chart-empty";
    empty.className = "empty";
    empty.textContent = "Waiting for the first five-minute sample.";
    chart.append(svg, empty);
    extra.append(stats, chart);
    return extra;
  }
  function drawCurrentChart() {
    if (state.snapshot) drawChart(state.snapshot.traffic);
  }
  function drawChart(traffic) {
    const svg = byId("chart");
    const empty = byId("chart-empty");
    const series = traffic.window?.series ?? [];
    const geometry = chartGeometry(seriesRates(series));
    if (!geometry) {
      empty.hidden = false;
      empty.textContent = series.length === 0 ? "Waiting for the first five-minute sample." : series.length === 1 ? "Collecting the five-minute window…" : "No traffic in the five-minute window.";
      svg.replaceChildren();
      return;
    }
    empty.hidden = true;
    svg.replaceChildren();
    svg.append(...chartNodes(geometry));
  }
  function chartNodes(geometry) {
    const width = 600;
    const height = 140;
    const padding = 8;
    const bottom = svgElement("line");
    bottom.classList.add("grid");
    setAttributes(bottom, {
      x1: String(padding),
      y1: String(height - padding),
      x2: String(width - padding),
      y2: String(height - padding)
    });
    const top = svgElement("line");
    top.classList.add("grid");
    setAttributes(top, {
      x1: String(padding),
      y1: String(padding),
      x2: String(width - padding),
      y2: String(padding)
    });
    const area = svgElement("path");
    area.classList.add("area");
    area.setAttribute("d", geometry.area);
    const line = svgElement("path");
    line.classList.add("line");
    line.setAttribute("d", geometry.line);
    const peak = svgElement("text");
    setAttributes(peak, {
      x: String(padding),
      y: String(padding - 2),
      fill: "currentColor",
      opacity: ".55",
      "font-size": "10"
    });
    peak.textContent = `peak ${geometry.peak.toFixed(1)}/s`;
    return [bottom, top, area, line, peak];
  }
  function svgElement(tag) {
    return document.createElementNS(SVG_NS, tag);
  }
  function setAttributes(element, attributes) {
    for (const [name, value] of Object.entries(attributes)) {
      element.setAttribute(name, value);
    }
  }
  function renderLinks(links) {
    const host = byId("links");
    host.replaceChildren();
    const entries = [
      ["Runtime console", links.runtime],
      ["Fleet dashboard", links.fleet]
    ];
    for (const [label, href] of entries) {
      if (!href) continue;
      const anchor = document.createElement("a");
      anchor.href = href;
      anchor.textContent = `${label} ↗`;
      anchor.rel = "noreferrer";
      anchor.target = "_blank";
      host.append(anchor);
    }
    host.hidden = host.childElementCount === 0;
  }
  function renderInventory(inventory) {
    const details = byId("inventory-details");
    const list = byId("inventory");
    list.replaceChildren();
    if (!inventory) {
      details.hidden = false;
      const item = document.createElement("div");
      const term = document.createElement("dt");
      term.textContent = "Inventory";
      const value = document.createElement("dd");
      value.textContent = "unavailable";
      item.append(term, value);
      list.append(item);
      return;
    }
    const values = [
      ["Tenants", inventory.tenants],
      ["Clients", inventory.clients],
      ["Active keys", inventory.active_keys],
      ["Enabled routes", inventory.enabled_routes],
      ["Upstreams", inventory.upstreams]
    ];
    for (const [label, value] of values) {
      const item = document.createElement("div");
      const term = document.createElement("dt");
      term.textContent = label;
      const definition = document.createElement("dd");
      definition.textContent = formatNumber(value);
      item.append(term, definition);
      list.append(item);
    }
    details.hidden = false;
  }
  function renderRuntimeHint(checks) {
    const hint = byId("runtime-hint");
    const runtime = checks.find((check) => check.id === "runtime");
    if (runtime && runtime.status === "disabled") {
      hint.hidden = false;
      hint.textContent = "Runtime card is off. Set RUNTIME_OPS_URL to include the runtime's operations listener.";
    } else {
      hint.hidden = true;
      hint.textContent = "";
    }
  }
  function tickFreshness() {
    const freshness = byId("freshness");
    if (!state.snapshot || state.loadedAt === null) {
      freshness.textContent = "not refreshed";
      delete freshness.dataset.stale;
      return;
    }
    if (state.paused) {
      freshness.textContent = "paused";
      delete freshness.dataset.stale;
      return;
    }
    const seconds = Math.max(0, Math.floor((Date.now() - state.loadedAt) / 1e3));
    const stale = seconds * 1e3 > STALE_MS || Boolean(state.lastError);
    freshness.textContent = (seconds < 2 ? "updated just now" : `updated ${seconds}s ago`) + (state.lastError ? " · stale" : "");
    freshness.dataset.stale = String(stale);
  }
  function forget(message) {
    state.generation += 1;
    state.token = "";
    state.snapshot = null;
    state.loadedAt = null;
    state.lastError = null;
    state.expanded = null;
    state.attentionSignature = null;
    if (state.timer !== null) clearTimeout(state.timer);
    for (const [, row] of state.rows) row.li.remove();
    state.rows.clear();
    byId("connect").hidden = false;
    byId("forget").hidden = true;
    byId("connect-button").disabled = false;
    byId("refresh").disabled = true;
    byId("pause").disabled = true;
    byId("pause").textContent = "Pause";
    byId("copy").disabled = true;
    byId("copy-link").disabled = true;
    byId("vitals").hidden = true;
    byId("systems-section").hidden = true;
    byId("attention").hidden = true;
    byId("attention-list").replaceChildren();
    byId("inventory-details").hidden = true;
    byId("inventory").replaceChildren();
    byId("runtime-hint").hidden = true;
    byId("links").hidden = true;
    byId("links").replaceChildren();
    byId("copy-status").textContent = "";
    state.paused = false;
    byId("environment").textContent = "—";
    byId("source").textContent = "local";
    byId("version").textContent = "version —";
    byId("uptime").textContent = "uptime —";
    byId("systems-count").textContent = "";
    byId("hero").dataset.status = "waiting";
    setTitle("waiting");
    setFavicon("waiting");
    byId("verdict").textContent = message ? "Token not accepted" : "Connect to this replica";
    byId("verdict-detail").textContent = message ?? "Enter an admin token with config:read to load the health snapshot.";
    if (message) {
      setNotice(message, "critical");
    } else {
      setNotice("");
    }
    tickFreshness();
    byId("token").value = "";
    byId("token").focus();
  }
  function findCheck(id) {
    return state.snapshot?.checks.find((check) => check.id === id) ?? null;
  }
  function reduceMotion() {
    return window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  }
  async function copySnapshot() {
    if (!state.snapshot) return;
    const text = JSON.stringify(state.snapshot, null, 2);
    const status = byId("copy-status");
    status.textContent = "";
    try {
      await writeClipboard(text);
      status.textContent = "Copied.";
    } catch {
      status.textContent = "Copy failed — open /v1/system/health directly.";
    }
    setTimeout(() => {
      status.textContent = "";
    }, 2500);
  }
  async function copyLink() {
    const status = byId("copy-status");
    status.textContent = "";
    try {
      await writeClipboard(location.href);
      status.textContent = "Link copied.";
    } catch {
      status.textContent = "Copy failed — copy the address bar.";
    }
    setTimeout(() => {
      status.textContent = "";
    }, 2500);
  }
  async function writeClipboard(text) {
    if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
      await navigator.clipboard.writeText(text);
      return;
    }
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.position = "fixed";
    area.style.opacity = "0";
    document.body.append(area);
    area.select();
    const copied = document.execCommand("copy");
    area.remove();
    if (!copied) throw new Error("copy unavailable");
  }
  byId("connect").addEventListener("submit", (event) => {
    event.preventDefault();
    const input = byId("token");
    const token = input.value.trim();
    if (!token) return;
    state.token = token;
    input.value = "";
    setNotice("");
    void load();
  });
  byId("refresh").addEventListener("click", () => {
    void load();
  });
  byId("pause").addEventListener("click", () => {
    state.paused = !state.paused;
    byId("pause").textContent = state.paused ? "Resume" : "Pause";
    if (state.timer !== null) clearTimeout(state.timer);
    if (state.paused) {
      tickFreshness();
      return;
    }
    void load();
  });
  byId("forget").addEventListener("click", () => {
    forget();
  });
  byId("copy").addEventListener("click", () => {
    void copySnapshot();
  });
  byId("copy-link").addEventListener("click", () => {
    void copyLink();
  });
  window.addEventListener("hashchange", () => {
    const id = location.hash.slice(1);
    if (!id) {
      state.expanded = null;
      refreshExpandedState();
      return;
    }
    if (state.rows.has(id)) openSystem(id, false);
  });
  document.addEventListener("visibilitychange", () => {
    if (state.timer !== null) clearTimeout(state.timer);
    if (!document.hidden && state.token && !state.paused) void load();
  });
  setInterval(tickFreshness, 1e3);
})();

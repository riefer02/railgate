import {
  attentionChecks,
  chartGeometry,
  errorRatio,
  errorTone,
  formatMs,
  formatNumber,
  formatUptime,
  formatWindow,
  heroCopy,
  seriesRates,
  STATUS_LABEL,
  TITLE,
  trafficStats,
  visibleChecks,
  type ChartGeometry,
  type Tone,
} from "./logic";
import type { Check } from "../generated/health/Check";
import type { Fact } from "../generated/health/Fact";
import type { Inventory } from "../generated/health/Inventory";
import type { Links } from "../generated/health/Links";
import type { OverallStatus } from "../generated/health/OverallStatus";
import type { Snapshot } from "../generated/health/Snapshot";
import type { Traffic } from "../generated/health/Traffic";
import { byId, HttpError, setText, span } from "../shared/dom";

const POLL_MS = 5000;
const STALE_MS = 15000;
const SVG_NS = "http://www.w3.org/2000/svg";

interface Row {
  li: HTMLLIElement;
  button: HTMLButtonElement;
  name: HTMLSpanElement;
  summary: HTMLSpanElement;
  stateLabel: HTMLSpanElement;
  detail: HTMLDivElement;
  signature: string | null;
}

interface State {
  token: string;
  snapshot: Snapshot | null;
  generation: number;
  timer: ReturnType<typeof setTimeout> | null;
  paused: boolean;
  expanded: string | null;
  rows: Map<string, Row>;
  loadedAt: number | null;
  lastError: string | null;
  attentionSignature: string | null;
}

const state: State = {
  token: "",
  snapshot: null,
  generation: 0,
  timer: null,
  paused: false,
  expanded: null,
  rows: new Map(),
  loadedAt: null,
  lastError: null,
  attentionSignature: null,
};

function setTone(element: HTMLElement, tone: Tone): void {
  if (tone) {
    element.dataset.tone = tone;
  } else {
    delete element.dataset.tone;
  }
}

function setNotice(
  message: string,
  tone: "degraded" | "critical" = "degraded",
): void {
  const notice = byId<HTMLDivElement>("notice");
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

function setBusy(busy: boolean): void {
  const connected = Boolean(state.token);
  byId<HTMLButtonElement>("connect-button").disabled = busy;
  byId<HTMLButtonElement>("refresh").disabled = busy || !connected;
  byId<HTMLButtonElement>("pause").disabled = busy || !connected;
  byId<HTMLButtonElement>("copy").disabled = busy || !state.snapshot;
  byId<HTMLButtonElement>("copy-link").disabled = busy || !state.snapshot;
}

function isErrorEnvelope(
  value: unknown,
): value is { error: { message?: string } } {
  if (typeof value !== "object" || value === null || !("error" in value)) {
    return false;
  }
  const error = (value as { error?: unknown }).error;
  return typeof error === "object" && error !== null;
}

async function api(path: string): Promise<Snapshot> {
  const response = await fetch(path, {
    headers: {
      authorization: `Bearer ${state.token}`,
      accept: "application/json",
    },
    cache: "no-store",
    redirect: "error",
    // A blackholed admin listener must surface as a failed refresh, not as a
    // console that stays disabled forever.
    signal: AbortSignal.timeout(10_000),
  });

  let body: unknown;
  try {
    body = await response.json();
  } catch {
    body = null;
  }

  if (!response.ok) {
    const message = isErrorEnvelope(body)
      ? body.error.message || `Request failed (${response.status})`
      : `Request failed (${response.status})`;
    throw new HttpError(message, response.status);
  }

  return body as Snapshot;
}

function schedule(): void {
  if (state.timer !== null) clearTimeout(state.timer);
  if (state.token && !state.paused && !document.hidden) {
    state.timer = setTimeout(() => {
      void load();
    }, POLL_MS);
  }
}

async function load(): Promise<void> {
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

      // A scope will not appear on its own; stop hammering the listener and
      // keep the last good snapshot visible until the operator changes token.
      state.paused = true;
      byId<HTMLButtonElement>("pause").textContent = "Resume";
      setNotice(
        "This token lacks config:read. Refresh paused; use Change token to enter a permitted token.",
        "critical",
      );
      tickFreshness();
      return;
    }

    state.lastError = error instanceof Error ? error.message : String(error);
    setNotice(
      `Refresh failed: ${state.lastError}. Showing the last good snapshot.`,
      "degraded",
    );
    tickFreshness();
  } finally {
    if (generation === state.generation) {
      setBusy(false);
      schedule();
    }
  }
}

function apply(data: Snapshot): void {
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

function showConnected(): void {
  byId<HTMLFormElement>("connect").hidden = true;
  byId<HTMLButtonElement>("forget").hidden = false;
  byId<HTMLElement>("vitals").hidden = false;
  byId<HTMLElement>("systems-section").hidden = false;
}

function setTitle(status: OverallStatus | "waiting"): void {
  document.title =
    status === "waiting"
      ? "System health · gateway"
      : `${TITLE[status]} · gateway`;
}

function setFavicon(status: OverallStatus | "waiting"): void {
  const color =
    status === "ok"
      ? "#067647"
      : status === "degraded"
        ? "#b54708"
        : status === "critical"
          ? "#b42318"
          : "#475467";
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><circle cx="16" cy="16" r="12" fill="${color}"/></svg>`;

  let link = document.querySelector<HTMLLinkElement>('link[rel="icon"]');
  if (!link) {
    link = document.createElement("link");
    link.rel = "icon";
    document.head.append(link);
  }
  link.href = `data:image/svg+xml,${encodeURIComponent(svg)}`;
}

function renderMeta(data: Snapshot): void {
  byId<HTMLSpanElement>("environment").textContent = data.replica.environment;
  byId<HTMLSpanElement>("source").textContent =
    `${data.source} · ${formatWindow(data.vitals.window_seconds)}`;
  byId<HTMLSpanElement>("version").textContent = `v${data.replica.version}`;
  byId<HTMLSpanElement>("uptime").textContent =
    `up ${formatUptime(data.replica.uptime_seconds)}`;
}

function renderHero(data: Snapshot): void {
  const copy = heroCopy(data.status, data.summary);
  const checked =
    data.summary.healthy + data.summary.degraded + data.summary.critical;

  byId<HTMLElement>("hero").dataset.status = data.status;
  setTitle(data.status);
  setFavicon(data.status);
  setText(byId<HTMLElement>("verdict"), copy.title);
  setText(byId<HTMLElement>("verdict-detail"), copy.detail);
  setText(
    byId<HTMLElement>("systems-count"),
    `${checked} system${checked === 1 ? "" : "s"}`,
  );
}

function renderVitals(vitals: Snapshot["vitals"]): void {
  const requests = vitals.requests || 0;
  const ratio = errorRatio(vitals);
  const scope =
    vitals.window_seconds === null
      ? formatWindow(null)
      : `last ${formatWindow(vitals.window_seconds)}`;

  const errorsBox = byId<HTMLElement>("vital-errors-box");
  setText(
    byId<HTMLElement>("vital-errors"),
    requests > 0 ? `${(ratio * 100).toFixed(2)}%` : "—",
  );
  setText(
    byId<HTMLElement>("vital-errors-note"),
    requests > 0 ? scope : "no traffic yet",
  );
  setTone(errorsBox, errorTone(ratio));

  setText(byId<HTMLElement>("vital-p99"), formatMs(vitals.p99_ms));
  setText(
    byId<HTMLElement>("vital-p99-note"),
    requests > 0 ? scope : "no traffic yet",
  );
  setText(byId<HTMLElement>("vital-requests"), formatNumber(requests));

  const circuitsBox = byId<HTMLElement>("vital-circuits-box");
  setText(
    byId<HTMLElement>("vital-circuits"),
    formatNumber(vitals.open_circuits),
  );
  setTone(circuitsBox, vitals.open_circuits > 0 ? "critical" : null);
}

function renderAttention(checks: Check[]): void {
  const section = byId<HTMLElement>("attention");
  const list = byId<HTMLUListElement>("attention-list");
  const items = attentionChecks(checks);

  const signature = JSON.stringify(
    items.map((check) => [check.id, check.status, check.summary]),
  );

  if (signature === state.attentionSignature) return;
  state.attentionSignature = signature;

  list.replaceChildren();
  section.hidden = items.length === 0;
  section.dataset.tone = items.some((check) => check.status === "critical")
    ? "critical"
    : "degraded";

  for (const check of items) {
    const item = document.createElement("li");
    const button = document.createElement("button");
    button.type = "button";
    button.dataset.status = check.status;

    button.append(
      span("status-dot"),
      span("attention-title", check.title),
      span("attention-summary", check.summary),
      span("attention-action", "View"),
    );

    button.addEventListener("click", () => openSystem(check.id, true));
    item.append(button);
    list.append(item);
  }
}

function renderSystems(checks: Check[]): void {
  const visible = visibleChecks(checks);
  const seen = new Set<string>();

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

  byId<HTMLElement>("systems-section").hidden = visible.length === 0;
}

function upsertRow(check: Check): void {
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
    byId<HTMLUListElement>("systems").append(li);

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

function toggleSystem(id: string): void {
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

function openSystem(id: string, scroll: boolean): void {
  if (!state.rows.has(id)) return;

  state.expanded = id;
  refreshExpandedState();
  syncHash(id);
  focusRow(id);

  if (scroll) {
    const behavior: ScrollBehavior = reduceMotion() ? "auto" : "smooth";
    state.rows.get(id)?.li.scrollIntoView({ block: "nearest", behavior });
  }
  if (id === "traffic") drawCurrentChart();
}

function syncHash(id: string | null): void {
  const url = id
    ? `${location.pathname}${location.search}#${id}`
    : `${location.pathname}${location.search}`;
  history.replaceState(null, "", url);
}

function focusRow(id: string): void {
  state.rows.get(id)?.button.focus({ preventScroll: true });
}

function refreshExpandedState(): void {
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

function renderDetail(row: Row, check: Check): void {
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

function appendFact(facts: HTMLDListElement, fact: Fact): void {
  const term = document.createElement("dt");
  term.textContent = fact.label;
  const value = document.createElement("dd");
  value.textContent = fact.value;
  if (fact.tone) value.dataset.tone = fact.tone;
  facts.append(term, value);
}

function trafficExtra(traffic: Traffic): HTMLElement {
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
    "Requests per second over the server's five-minute window",
  );

  const empty = document.createElement("p");
  empty.id = "chart-empty";
  empty.className = "empty";
  empty.textContent = "Waiting for the first five-minute sample.";

  chart.append(svg, empty);
  extra.append(stats, chart);
  return extra;
}

function drawCurrentChart(): void {
  if (state.snapshot) drawChart(state.snapshot.traffic);
}

function drawChart(traffic: Traffic): void {
  const svg = byId<SVGSVGElement>("chart");
  const empty = byId<HTMLParagraphElement>("chart-empty");
  const series = traffic.window?.series ?? [];
  const geometry = chartGeometry(seriesRates(series));

  if (!geometry) {
    empty.hidden = false;
    empty.textContent =
      series.length === 0
        ? "Waiting for the first five-minute sample."
        : series.length === 1
          ? "Collecting the five-minute window…"
          : "No traffic in the five-minute window.";
    svg.replaceChildren();
    return;
  }

  empty.hidden = true;
  svg.replaceChildren();
  svg.append(...chartNodes(geometry));
}

function chartNodes(geometry: ChartGeometry): SVGElement[] {
  const width = 600;
  const height = 140;
  const padding = 8;

  const bottom = svgElement("line");
  bottom.classList.add("grid");
  setAttributes(bottom, {
    x1: String(padding),
    y1: String(height - padding),
    x2: String(width - padding),
    y2: String(height - padding),
  });

  const top = svgElement("line");
  top.classList.add("grid");
  setAttributes(top, {
    x1: String(padding),
    y1: String(padding),
    x2: String(width - padding),
    y2: String(padding),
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
    "font-size": "10",
  });
  peak.textContent = `peak ${geometry.peak.toFixed(1)}/s`;

  return [bottom, top, area, line, peak];
}

function svgElement<K extends keyof SVGElementTagNameMap>(
  tag: K,
): SVGElementTagNameMap[K] {
  return document.createElementNS(SVG_NS, tag);
}

function setAttributes(
  element: Element,
  attributes: Record<string, string>,
): void {
  for (const [name, value] of Object.entries(attributes)) {
    element.setAttribute(name, value);
  }
}

function renderLinks(links: Links): void {
  const host = byId<HTMLElement>("links");
  host.replaceChildren();

  const entries: Array<[string, string | null]> = [
    ["Runtime console", links.runtime],
    ["Fleet dashboard", links.fleet],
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

function renderInventory(inventory: Inventory | null): void {
  const details = byId<HTMLDetailsElement>("inventory-details");
  const list = byId<HTMLDListElement>("inventory");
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

  const values: Array<[string, number]> = [
    ["Tenants", inventory.tenants],
    ["Clients", inventory.clients],
    ["Active keys", inventory.active_keys],
    ["Enabled routes", inventory.enabled_routes],
    ["Upstreams", inventory.upstreams],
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

function renderRuntimeHint(checks: Check[]): void {
  const hint = byId<HTMLParagraphElement>("runtime-hint");
  const runtime = checks.find((check) => check.id === "runtime");

  if (runtime && runtime.status === "disabled") {
    hint.hidden = false;
    hint.textContent =
      "Runtime card is off. Set RUNTIME_OPS_URL to include the runtime's operations listener.";
  } else {
    hint.hidden = true;
    hint.textContent = "";
  }
}

function tickFreshness(): void {
  const freshness = byId<HTMLSpanElement>("freshness");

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

  const seconds = Math.max(0, Math.floor((Date.now() - state.loadedAt) / 1000));
  const stale = seconds * 1000 > STALE_MS || Boolean(state.lastError);
  freshness.textContent =
    (seconds < 2 ? "updated just now" : `updated ${seconds}s ago`) +
    (state.lastError ? " · stale" : "");
  freshness.dataset.stale = String(stale);
}

function forget(message?: string): void {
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

  byId<HTMLFormElement>("connect").hidden = false;
  byId<HTMLButtonElement>("forget").hidden = true;
  byId<HTMLButtonElement>("connect-button").disabled = false;
  byId<HTMLButtonElement>("refresh").disabled = true;
  byId<HTMLButtonElement>("pause").disabled = true;
  byId<HTMLButtonElement>("pause").textContent = "Pause";
  byId<HTMLButtonElement>("copy").disabled = true;
  byId<HTMLButtonElement>("copy-link").disabled = true;
  byId<HTMLElement>("vitals").hidden = true;
  byId<HTMLElement>("systems-section").hidden = true;
  byId<HTMLElement>("attention").hidden = true;
  byId<HTMLElement>("attention-list").replaceChildren();
  byId<HTMLDetailsElement>("inventory-details").hidden = true;
  byId<HTMLDListElement>("inventory").replaceChildren();
  byId<HTMLParagraphElement>("runtime-hint").hidden = true;
  byId<HTMLElement>("links").hidden = true;
  byId<HTMLElement>("links").replaceChildren();
  byId<HTMLSpanElement>("copy-status").textContent = "";
  state.paused = false;

  byId<HTMLSpanElement>("environment").textContent = "—";
  byId<HTMLSpanElement>("source").textContent = "local";
  byId<HTMLSpanElement>("version").textContent = "version —";
  byId<HTMLSpanElement>("uptime").textContent = "uptime —";
  byId<HTMLSpanElement>("systems-count").textContent = "";
  byId<HTMLElement>("hero").dataset.status = "waiting";
  setTitle("waiting");
  setFavicon("waiting");
  byId<HTMLElement>("verdict").textContent = message
    ? "Token not accepted"
    : "Connect to this replica";
  byId<HTMLElement>("verdict-detail").textContent =
    message ??
    "Enter an admin token with config:read to load the health snapshot.";

  if (message) {
    setNotice(message, "critical");
  } else {
    setNotice("");
  }

  tickFreshness();
  byId<HTMLInputElement>("token").value = "";
  byId<HTMLInputElement>("token").focus();
}

function findCheck(id: string): Check | null {
  return state.snapshot?.checks.find((check) => check.id === id) ?? null;
}

function reduceMotion(): boolean {
  return window.matchMedia("(prefers-reduced-motion: reduce)").matches;
}

async function copySnapshot(): Promise<void> {
  if (!state.snapshot) return;

  const text = JSON.stringify(state.snapshot, null, 2);
  const status = byId<HTMLSpanElement>("copy-status");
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

async function copyLink(): Promise<void> {
  const status = byId<HTMLSpanElement>("copy-status");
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

async function writeClipboard(text: string): Promise<void> {
  if (
    navigator.clipboard &&
    typeof navigator.clipboard.writeText === "function"
  ) {
    await navigator.clipboard.writeText(text);
    return;
  }

  // The admin listener may be reached over plain http, where the async
  // clipboard API is unavailable. Keep a local fallback instead of failing the
  // action on a secure-context check the operator cannot see.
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

byId<HTMLFormElement>("connect").addEventListener("submit", (event) => {
  event.preventDefault();
  const input = byId<HTMLInputElement>("token");
  const token = input.value.trim();
  if (!token) return;

  state.token = token;
  input.value = "";
  setNotice("");
  void load();
});

byId<HTMLButtonElement>("refresh").addEventListener("click", () => {
  void load();
});

byId<HTMLButtonElement>("pause").addEventListener("click", () => {
  state.paused = !state.paused;
  byId<HTMLButtonElement>("pause").textContent = state.paused
    ? "Resume"
    : "Pause";
  if (state.timer !== null) clearTimeout(state.timer);

  if (state.paused) {
    tickFreshness();
    return;
  }

  void load();
});

byId<HTMLButtonElement>("forget").addEventListener("click", () => {
  forget();
});

byId<HTMLButtonElement>("copy").addEventListener("click", () => {
  void copySnapshot();
});

byId<HTMLButtonElement>("copy-link").addEventListener("click", () => {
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

setInterval(tickFreshness, 1000);

import type { components } from "../generated/job-api";
import type { OpsSnapshot } from "../generated/runtime/OpsSnapshot";
import { byId, span } from "../shared/dom";

type ApprovalSummary = components["schemas"]["ApprovalSummary"];
type ApprovalRecord = components["schemas"]["ApprovalRecord"];

type ActionKind = "allow" | "deny" | "revoke";

interface PendingAction {
  approvalId: string;
  kind: ActionKind;
}

interface State {
  token: string;
  pending: ApprovalSummary[];
  selected: string | null;
  detail: ApprovalRecord | null;
  pendingAction: PendingAction | null;
  submitting: boolean;
}

const state: State = {
  token: "",
  pending: [],
  selected: null,
  detail: null,
  pendingAction: null,
  submitting: false,
};

function show(message: string, kind: "ok" | "error" | null): void {
  const banner = byId<HTMLDivElement>("banner");
  banner.textContent = message;
  banner.className = kind ? `banner ${kind}` : "banner";
}

function isErrorEnvelope(
  value: unknown,
): value is { message?: string; code?: string } {
  return typeof value === "object" && value !== null;
}

async function api<T>(
  path: string,
  options: { method?: string; body?: unknown; auth?: boolean } = {},
): Promise<T> {
  const headers: Record<string, string> = {
    "content-type": "application/json",
  };
  if (options.auth !== false) {
    headers.authorization = `Bearer ${state.token}`;
  }

  const response = await fetch(path, {
    method: options.method,
    body: options.body === undefined ? undefined : JSON.stringify(options.body),
    headers,
    // A stalled listener must not leave the console waiting forever.
    signal: AbortSignal.timeout(10_000),
  });

  if (!response.ok) {
    let detail = `${response.status} ${response.statusText}`;
    try {
      const body: unknown = await response.json();
      if (isErrorEnvelope(body)) {
        detail = body.message || body.code || detail;
      }
    } catch {
      // Keep the status line.
    }
    throw new Error(detail);
  }

  return response.status === 204
    ? (undefined as T)
    : ((await response.json()) as T);
}

async function loadOps(): Promise<void> {
  const host = byId<HTMLDivElement>("queue-body");

  try {
    renderOps(host, await api<OpsSnapshot>("ops/summary", { auth: false }));
  } catch {
    host.replaceChildren();
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = "Queue summary unavailable.";
    host.append(empty);
  }
}

function renderOps(host: HTMLDivElement, snapshot: OpsSnapshot): void {
  host.replaceChildren();

  const stats = document.createElement("div");
  stats.className = "queue-stats";
  const counts = snapshot.jobs.counts;

  addStat(stats, "Queued", formatCount(counts.queued));
  addStat(stats, "Running", formatCount(counts.running));
  addStat(
    stats,
    "Awaiting approval",
    formatCount(counts.awaiting_approval),
    counts.awaiting_approval > 0 ? "warn" : null,
  );
  addStat(
    stats,
    "Retrying",
    formatCount(counts.retrying),
    counts.retrying > 0 ? "warn" : null,
  );
  addStat(stats, "Failed (retained)", formatCount(counts.failed));
  addStat(stats, "Active tenants", formatCount(counts.active_tenants));
  addStat(
    stats,
    "Saturated tenants",
    formatCount(counts.saturated_tenants),
    counts.saturated_tenants > 0 ? "critical" : null,
  );
  addStat(
    stats,
    "Pending approvals",
    formatCount(snapshot.approvals.pending),
    snapshot.approvals.pending > 0 ? "warn" : null,
  );
  addStat(
    stats,
    "Expiring < 1h",
    formatCount(snapshot.approvals.expiring_within_hour),
    snapshot.approvals.expiring_within_hour > 0 ? "critical" : null,
  );
  addStat(
    stats,
    "Oldest queued",
    formatAge(snapshot.jobs.oldest_queued_seconds),
  );
  addStat(
    stats,
    "Oldest runnable",
    formatAge(snapshot.jobs.oldest_runnable_seconds),
  );
  addStat(
    stats,
    "Worker heartbeat",
    `${formatAge(snapshot.worker.heartbeat_age_seconds)}${snapshot.worker.ready ? "" : " · stale"}`,
    snapshot.worker.ready ? null : "critical",
  );

  host.append(stats);

  const note = document.createElement("p");
  note.className = "queue-note";
  note.textContent = snapshot.worker.ready
    ? `Heartbeat threshold ${formatAge(snapshot.worker.stale_after_seconds)}. Counts are current rows; terminal counts are retained.`
    : `Worker heartbeat is older than ${formatAge(snapshot.worker.stale_after_seconds)}; readiness is failing.`;
  if (!snapshot.worker.ready) note.dataset.tone = "critical";
  host.append(note);
}

function addStat(
  host: HTMLElement,
  label: string,
  value: string,
  tone: "warn" | "critical" | null = null,
): void {
  const card = document.createElement("div");
  card.className = "queue-stat";
  if (tone) card.dataset.tone = tone;

  const name = document.createElement("span");
  name.textContent = label;
  const strong = document.createElement("strong");
  strong.textContent = value;
  card.append(name, strong);
  host.append(card);
}

function formatCount(value: number): string {
  return new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 }).format(
    value,
  );
}

function formatAge(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return "—";
  const total = Math.floor(seconds);
  if (total < 60) return `${total}s`;
  if (total < 3_600) return `${Math.floor(total / 60)}m`;
  if (total < 86_400) return `${Math.floor(total / 3_600)}h`;
  return `${Math.floor(total / 86_400)}d`;
}

async function loadPending(quiet = false): Promise<boolean> {
  if (!state.token) {
    renderEmptyPending("Enter a token to load.");
    return false;
  }

  try {
    state.pending = await api<ApprovalSummary[]>("approvals?limit=100");
    renderPending();
    if (!quiet) show("", null);
    if (state.selected) {
      await loadDetail(state.selected);
    } else {
      clearDetail("Select a pending approval.");
    }
    return true;
  } catch (error) {
    show(error instanceof Error ? error.message : String(error), "error");
    return false;
  }
}

function renderEmptyPending(message: string): void {
  const host = byId<HTMLDivElement>("pending");
  host.replaceChildren();
  const empty = document.createElement("div");
  empty.className = "empty";
  empty.textContent = message;
  host.append(empty);
}

function clearDetail(message: string): void {
  state.detail = null;
  state.pendingAction = null;
  const host = byId<HTMLDivElement>("detail");
  host.replaceChildren();
  const empty = document.createElement("div");
  empty.className = "empty";
  empty.textContent = message;
  host.append(empty);
}

function renderPending(): void {
  const host = byId<HTMLDivElement>("pending");

  if (state.pending.length === 0) {
    renderEmptyPending("No approvals are waiting.");
    return;
  }

  const table = document.createElement("table");
  const head = document.createElement("thead");
  const headerRow = document.createElement("tr");
  for (const label of ["Job", "Requested by", "Items", "Expires"]) {
    const cell = document.createElement("th");
    cell.textContent = label;
    headerRow.append(cell);
  }
  head.append(headerRow);

  const body = document.createElement("tbody");
  for (const record of state.pending) {
    const row = document.createElement("tr");
    row.className = "selectable";

    const job = document.createElement("td");
    const jobLink = document.createElement("button");
    jobLink.type = "button";
    jobLink.className = "job-link mono";
    jobLink.textContent = `job ${record.job_id.slice(0, 8)}…`;
    jobLink.addEventListener("click", (event) => {
      event.stopPropagation();
      void loadDetail(record.id);
    });
    const approvalId = span("muted mono", `${record.id.slice(0, 8)}…`);
    job.append(jobLink, document.createElement("br"), approvalId);

    const requestedBy = document.createElement("td");
    requestedBy.textContent = record.requested_by.sub;

    const items = document.createElement("td");
    items.textContent = String(record.item_count);

    const expires = document.createElement("td");
    expires.className = "muted";
    expires.textContent = new Date(record.expires_at).toLocaleString();

    row.append(job, requestedBy, items, expires);
    row.addEventListener("click", () => {
      void loadDetail(record.id);
    });
    body.append(row);
  }

  table.append(head, body);
  host.replaceChildren(table);
}

async function loadDetail(id: string): Promise<void> {
  state.selected = id;
  state.pendingAction = null;
  const host = byId<HTMLDivElement>("detail");
  host.replaceChildren();
  const loading = document.createElement("div");
  loading.className = "empty";
  loading.textContent = "Loading…";
  host.append(loading);

  try {
    const jobId = state.pending.find((record) => record.id === id)?.job_id;
    if (!jobId) throw new Error("approval is no longer pending");

    const records = await api<ApprovalRecord[]>(
      `jobs/${encodeURIComponent(jobId)}/approvals`,
    );
    const record = records.find((candidate) => candidate.request.id === id);
    if (!record) throw new Error("approval not found");
    state.detail = record;
    renderDetail(record);
  } catch (error) {
    clearDetail(error instanceof Error ? error.message : String(error));
  }
}

function renderDetail(record: ApprovalRecord): void {
  const request = record.request;
  const decision = record.decision;
  const events = record.events;
  const items = record.items;
  const allowed =
    !decision &&
    !events.some(
      (event) => event.kind === "revoked" || event.kind === "expired",
    );

  const host = byId<HTMLDivElement>("detail");
  host.replaceChildren();

  const detail = document.createElement("div");
  detail.className = "detail";

  const kv = document.createElement("dl");
  kv.className = "kv";
  appendValue(kv, "Approval", request.id, "mono");
  appendValue(kv, "Job", request.job_id, "mono");
  appendValue(kv, "Tenant", request.tenant_id);
  appendValue(kv, "Mode", request.mode, undefined, true);
  appendValue(
    kv,
    "Requested by",
    request.requested_by.iss
      ? `${request.requested_by.sub} (${request.requested_by.iss})`
      : request.requested_by.sub,
  );
  appendValue(kv, "Expires", new Date(request.expires_at).toLocaleString());
  appendValue(
    kv,
    "Decision",
    decision
      ? `${decision.decision} by ${decision.approver.sub}${
          decision.reason ? ` — ${decision.reason}` : ""
        }`
      : "pending",
  );

  const actions = document.createElement("div");
  const actionsTitle = document.createElement("h3");
  actionsTitle.style.fontSize = ".85rem";
  actionsTitle.style.margin = "0 0 .4rem";
  actionsTitle.textContent = "Actions";
  actions.append(actionsTitle);

  for (const item of items) {
    const event = document.createElement("div");
    event.className = "event";

    const summary = document.createElement("div");
    const tool = document.createElement("strong");
    tool.textContent = item.action.tool_name;
    summary.append(tool, document.createTextNode(" "));
    summary.append(span("muted mono", `#${item.item_index}`));

    const target = document.createElement("div");
    target.className = "muted";
    target.textContent = `${item.action.target || "no target"} · ${item.action.risk_classes.join(", ")}`;

    const actionId = document.createElement("div");
    actionId.className = "mono muted";
    actionId.textContent = item.action.id;

    const payload = document.createElement("div");
    payload.className = "mono muted";
    payload.textContent =
      `payload ${item.action.payload_hash.slice(0, 16)}…` +
      (item.action.scopes?.length
        ? ` · scopes ${item.action.scopes.join(" ")}`
        : "");

    event.append(summary, target, actionId, payload);
    actions.append(event);
  }

  const pending =
    state.pendingAction?.approvalId === request.id
      ? state.pendingAction.kind
      : null;

  if (pending) {
    actions.append(actionForm(record, pending));
  } else {
    const buttons = document.createElement("div");
    buttons.className = "actions";
    buttons.append(
      actionButton("Allow", "primary", !allowed, () => {
        state.pendingAction = { approvalId: request.id, kind: "allow" };
        renderDetail(record);
      }),
      actionButton("Deny", "danger", !allowed, () => {
        state.pendingAction = { approvalId: request.id, kind: "deny" };
        renderDetail(record);
      }),
      actionButton(
        "Revoke",
        "danger",
        events.some(
          (event) => event.kind === "revoked" || event.kind === "expired",
        ),
        () => {
          state.pendingAction = { approvalId: request.id, kind: "revoke" };
          renderDetail(record);
        },
      ),
    );
    actions.append(buttons);
  }

  const lifecycle = document.createElement("div");
  const lifecycleTitle = document.createElement("h3");
  lifecycleTitle.style.fontSize = ".85rem";
  lifecycleTitle.style.margin = "0 0 .4rem";
  lifecycleTitle.textContent = "Lifecycle";
  lifecycle.append(lifecycleTitle);

  if (events.length > 0) {
    for (const event of events) {
      const row = document.createElement("div");
      row.className = `event ${event.kind}`;
      const kind = document.createElement("strong");
      kind.textContent = event.kind;
      row.append(kind, document.createTextNode(" "));
      row.append(span("muted", new Date(event.happened_at).toLocaleString()));
      if (event.actor) {
        row.append(
          document.createTextNode(" "),
          span("muted", `by ${event.actor.sub}`),
        );
      }
      if (event.reason) {
        const reason = document.createElement("div");
        reason.textContent = event.reason;
        row.append(reason);
      }
      if (event.error_code) {
        const error = document.createElement("div");
        error.className = "mono";
        error.textContent = event.error_code;
        row.append(error);
      }
      lifecycle.append(row);
    }
  } else {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = "No lifecycle events yet.";
    lifecycle.append(empty);
  }

  if (record.consumptions.length > 0) {
    const consumed = document.createElement("div");
    consumed.className = "muted";
    consumed.textContent = `Consumed attempts: ${record.consumptions
      .map((item) => item.attempt)
      .join(", ")}`;
    lifecycle.append(consumed);
  }

  detail.append(kv, actions, lifecycle);
  host.append(detail);
}

function appendValue(
  list: HTMLDListElement,
  label: string,
  value: string,
  className?: string,
  pill = false,
): void {
  const term = document.createElement("dt");
  term.textContent = label;

  const definition = document.createElement("dd");
  if (className) definition.className = className;

  if (pill) {
    const badge = document.createElement("span");
    badge.className = "pill";
    badge.textContent = value;
    definition.append(badge);
  } else {
    definition.textContent = value;
  }

  list.append(term, definition);
}

function actionButton(
  label: string,
  className: string,
  disabled: boolean,
  onClick: () => void,
): HTMLButtonElement {
  const button = document.createElement("button");
  button.type = "button";
  button.className = className;
  button.textContent = label;
  button.disabled = disabled;
  button.addEventListener("click", onClick);
  return button;
}

function actionForm(record: ApprovalRecord, kind: ActionKind): HTMLFormElement {
  const form = document.createElement("form");
  form.className = "action-form";

  const intro = document.createElement("p");
  intro.className = "action-intro";
  intro.textContent =
    kind === "revoke"
      ? "Revoke this approval? A waiting or queued job will fail."
      : `${kind === "allow" ? "Allow" : "Deny"} this action?`;

  const label = document.createElement("label");
  label.append("Reason (optional) ");
  const input = document.createElement("input");
  input.name = "reason";
  input.maxLength = 1024;
  input.placeholder = "reason";
  label.append(input);

  const confirm = document.createElement("button");
  confirm.type = "submit";
  confirm.className = kind === "allow" ? "primary" : "danger";
  confirm.textContent = kind === "revoke" ? "Revoke" : "Confirm";

  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.textContent = "Cancel";
  cancel.addEventListener("click", () => {
    state.pendingAction = null;
    renderDetail(record);
  });

  form.append(intro, label, confirm, cancel);
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    void submitAction(record, kind, input.value);
  });

  queueMicrotask(() => input.focus());
  return form;
}

async function submitAction(
  record: ApprovalRecord,
  kind: ActionKind,
  reason: string,
): Promise<void> {
  const id = record.request.id;

  // A double click or Enter must not send the same decision twice while the
  // first request is still in flight.
  if (state.submitting) return;
  state.submitting = true;

  try {
    if (kind === "revoke") {
      await api(`approvals/${encodeURIComponent(id)}/revoke`, {
        method: "POST",
        body: { reason: reason || null },
      });
    } else {
      await api(`approvals/${encodeURIComponent(id)}/decision`, {
        method: "POST",
        body: { decision: kind, reason: reason || null },
      });
    }

    state.pendingAction = null;
    state.selected = null;
    state.detail = null;
    if (await loadPending(true)) {
      void loadOps();
      show(
        kind === "revoke"
          ? "Approval revoked."
          : `Approval ${kind === "allow" ? "allowed" : "denied"}.`,
        "ok",
      );
    }
  } catch (error) {
    show(error instanceof Error ? error.message : String(error), "error");
  } finally {
    state.submitting = false;
  }
}

byId<HTMLButtonElement>("save").addEventListener("click", () => {
  const input = byId<HTMLInputElement>("token");
  state.token = input.value.trim();
  input.value = "";
  void loadPending();
});

byId<HTMLButtonElement>("refresh").addEventListener("click", () => {
  void loadPending();
  void loadOps();
});

byId<HTMLInputElement>("token").addEventListener("keydown", (event) => {
  if (event.key === "Enter") byId<HTMLButtonElement>("save").click();
});

void loadOps();
setInterval(() => {
  if (!document.hidden) void loadOps();
}, 10_000);

import type { QualityAssignment } from "../generated/admin/QualityAssignment";
import type { ReviewDecision } from "../generated/admin/ReviewDecision";
import { byId, HttpError, setText } from "../shared/dom";

interface Credentials {
  token: string;
  tenant: string;
  day: string;
}

type ReviewVerdict = "pass" | "corrected";

let session: Credentials | undefined;
let assignments: QualityAssignment[] = [];

const day = byId<HTMLInputElement>("day");
day.value = new Date(Date.now() - 86_400_000).toISOString().slice(0, 10);

function decision(): ReviewVerdict {
  const checked = byId<HTMLFieldSetElement>(
    "decision",
  ).querySelector<HTMLInputElement>('input[name="verdict"]:checked');
  return checked?.value === "corrected" ? "corrected" : "pass";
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

async function request<T>(
  path: string,
  credentials: Credentials,
  body?: ReviewDecision,
): Promise<T> {
  const headers: Record<string, string> = {
    authorization: `Bearer ${credentials.token}`,
  };
  if (body) headers["content-type"] = "application/json";

  const response = await fetch(path, {
    method: body ? "POST" : "GET",
    headers,
    body: body ? JSON.stringify(body) : undefined,
    cache: "no-store",
    redirect: "error",
    signal: AbortSignal.timeout(10_000),
  });

  let result: unknown;
  try {
    result = await response.json();
  } catch {
    result = null;
  }

  if (!response.ok) {
    const message = isErrorEnvelope(result)
      ? result.error.message || `Request failed (${response.status})`
      : `Request failed (${response.status})`;
    throw new HttpError(message, response.status);
  }

  return result as T;
}

function render(): void {
  const item = assignments[0];
  byId<HTMLElement>("assignment").hidden = !item;
  setText(
    byId<HTMLElement>("status"),
    item
      ? `${assignments.length} assignments remaining`
      : "All assignments reviewed.",
  );

  if (!item) {
    day.focus();
    return;
  }

  setText(byId<HTMLElement>("artifact"), `${item.kind} ${item.artifact_id}`);
  byId<HTMLElement>("priority").hidden = !item.priority_slice;
  byId<HTMLElement>("random").hidden = !item.random_slice;
  setText(
    byId<HTMLElement>("reference"),
    item.external_ref || item.artifact_id,
  );
  setText(
    byId<HTMLElement>("evidence"),
    item.evidence_refs.join(", ") || "None recorded",
  );
  setText(
    byId<HTMLElement>("rules"),
    `${item.rules_verdict} (${item.rules_reason})`,
  );
  byId<HTMLInputElement>("accept").checked = true;
  byId<HTMLInputElement>("reason").value = "accepted";
  byId<HTMLElement>("artifact").focus();
}

async function openAssignments(event: SubmitEvent): Promise<void> {
  event.preventDefault();

  const form = event.currentTarget as HTMLFormElement;
  const button = form.querySelector<HTMLButtonElement>("button");
  if (button) button.disabled = true;
  byId<HTMLElement>("assignment").hidden = true;

  const credentials: Credentials = {
    token: byId<HTMLInputElement>("token").value || session?.token || "",
    tenant: byId<HTMLInputElement>("tenant").value,
    day: day.value,
  };

  try {
    const query = new URLSearchParams({
      tenant: credentials.tenant,
      day: credentials.day,
    });
    assignments = await request<QualityAssignment[]>(
      `/v1/quality/queue?${query.toString()}`,
      credentials,
    );
    session = credentials;
    byId<HTMLInputElement>("token").value = "";
    byId<HTMLInputElement>("token").required = false;
    render();
  } catch (error) {
    setText(
      byId<HTMLElement>("status"),
      error instanceof Error ? error.message : String(error),
    );
    byId<HTMLInputElement>("token").focus();
  } finally {
    if (button) button.disabled = false;
  }
}

async function submitReview(event: SubmitEvent): Promise<void> {
  event.preventDefault();

  const button = byId<HTMLButtonElement>("save");
  button.disabled = true;
  const item = assignments[0];
  const previous = session;

  if (!item || !previous) {
    button.disabled = false;
    return;
  }

  try {
    await request("/v1/quality/review", previous, {
      tenant: previous.tenant,
      day: previous.day,
      artifact: item.artifact_id,
      verdict: decision(),
      reason: byId<HTMLInputElement>("reason").value,
    });

    if (session === previous && assignments[0] === item) {
      assignments.shift();
      render();
    }
  } catch (error) {
    const message =
      error instanceof HttpError && error.status === 409
        ? "This assignment already has a verdict. Reload assignments."
        : error instanceof Error
          ? error.message
          : String(error);
    setText(byId<HTMLElement>("status"), message);
  } finally {
    button.disabled = false;
  }
}

byId<HTMLFormElement>("open").addEventListener("submit", (event) => {
  void openAssignments(event);
});

byId<HTMLFieldSetElement>("decision").addEventListener("change", () => {
  byId<HTMLInputElement>("reason").value =
    decision() === "pass" ? "accepted" : "";
});

byId<HTMLFormElement>("review").addEventListener("submit", (event) => {
  void submitReview(event);
});

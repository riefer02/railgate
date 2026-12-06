"use strict";

const byId = (id) => document.getElementById(id);
const decision = () => byId("decision").querySelector("input:checked").value;
const day = byId("day");
day.value = new Date(Date.now() - 86400000).toISOString().slice(0, 10);

let session;
let assignments = [];

async function request(path, credentials, body) {
  const headers = { Authorization: `Bearer ${credentials.token}` };
  if (body) headers["Content-Type"] = "application/json";
  const response = await fetch(path, {
    method: body ? "POST" : "GET",
    headers,
    body: body ? JSON.stringify(body) : undefined,
    cache: "no-store",
    redirect: "error",
  });
  const result = await response.json();
  if (!response.ok) {
    const failure = new Error(result.error?.message || `Request failed (${response.status})`);
    failure.status = response.status;
    throw failure;
  }
  return result;
}

function render() {
  const item = assignments[0];
  byId("assignment").hidden = !item;
  byId("status").textContent = item ? `${assignments.length} assignments remaining` : "All assignments reviewed.";
  if (!item) {
    byId("day").focus();
    return;
  }
  byId("artifact").textContent = `${item.kind} ${item.artifact_id}`;
  byId("priority").hidden = !item.priority_slice;
  byId("random").hidden = !item.random_slice;
  byId("reference").textContent = item.external_ref || item.artifact_id;
  byId("evidence").textContent = item.evidence_refs.join(", ") || "None recorded";
  byId("rules").textContent = `${item.rules_verdict} (${item.rules_reason})`;
  byId("accept").checked = true;
  byId("reason").value = "accepted";
  byId("artifact").focus();
}

byId("open").addEventListener("submit", async (event) => {
  event.preventDefault();
  const button = event.currentTarget.querySelector("button");
  button.disabled = true;
  byId("assignment").hidden = true;
  const credentials = {
    token: byId("token").value || session?.token,
    tenant: byId("tenant").value,
    day: day.value,
  };
  try {
    const query = new URLSearchParams({ tenant: credentials.tenant, day: credentials.day });
    assignments = await request(`/v1/quality/queue?${query}`, credentials);
    session = credentials;
    byId("token").value = "";
    byId("token").required = false;
    render();
  } catch (failure) {
    byId("status").textContent = failure.message;
    byId("token").focus();
  } finally {
    button.disabled = false;
  }
});

byId("decision").addEventListener("change", () => {
  byId("reason").value = decision() === "pass" ? "accepted" : "";
});

byId("review").addEventListener("submit", async (event) => {
  event.preventDefault();
  const button = byId("save");
  button.disabled = true;
  const item = assignments[0];
  const previous = session;
  try {
    await request("/v1/quality/review", previous, {
      tenant: previous.tenant,
      day: previous.day,
      artifact: item.artifact_id,
      verdict: decision(),
      reason: byId("reason").value,
    });
    if (session === previous && assignments[0] === item) {
      assignments.shift();
      render();
    }
  } catch (failure) {
    byId("status").textContent = failure.status === 409
      ? "This assignment already has a verdict. Reload assignments."
      : failure.message;
  } finally {
    button.disabled = false;
  }
});

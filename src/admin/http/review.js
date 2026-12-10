/* Generated from web/src by `just js-build`; do not edit. */
"use strict";
(() => {
  var __defProp = Object.defineProperty;
  var __defNormalProp = (obj, key, value) => key in obj ? __defProp(obj, key, { enumerable: true, configurable: true, writable: true, value }) : obj[key] = value;
  var __publicField = (obj, key, value) => __defNormalProp(obj, typeof key !== "symbol" ? key + "" : key, value);

  // src/shared/dom.ts
  function byId(id) {
    const element = document.getElementById(id);
    if (!element) throw new Error(`page markup is missing #${id}`);
    return element;
  }
  function setText(element, text) {
    if (element.textContent !== text) element.textContent = text;
  }
  var HttpError = class extends Error {
    constructor(message, status) {
      super(message);
      __publicField(this, "status");
      this.name = "HttpError";
      this.status = status;
    }
  };

  // src/gateway/review.ts
  var session;
  var assignments = [];
  var day = byId("day");
  day.value = new Date(Date.now() - 864e5).toISOString().slice(0, 10);
  function decision() {
    const checked = byId(
      "decision"
    ).querySelector('input[name="verdict"]:checked');
    return checked?.value === "corrected" ? "corrected" : "pass";
  }
  function isErrorEnvelope(value) {
    if (typeof value !== "object" || value === null || !("error" in value)) {
      return false;
    }
    const error = value.error;
    return typeof error === "object" && error !== null;
  }
  async function request(path, credentials, body) {
    const headers = {
      authorization: `Bearer ${credentials.token}`
    };
    if (body) headers["content-type"] = "application/json";
    const response = await fetch(path, {
      method: body ? "POST" : "GET",
      headers,
      body: body ? JSON.stringify(body) : void 0,
      cache: "no-store",
      redirect: "error",
      signal: AbortSignal.timeout(1e4)
    });
    let result;
    try {
      result = await response.json();
    } catch {
      result = null;
    }
    if (!response.ok) {
      const message = isErrorEnvelope(result) ? result.error.message || `Request failed (${response.status})` : `Request failed (${response.status})`;
      throw new HttpError(message, response.status);
    }
    return result;
  }
  function render() {
    const item = assignments[0];
    byId("assignment").hidden = !item;
    setText(
      byId("status"),
      item ? `${assignments.length} assignments remaining` : "All assignments reviewed."
    );
    if (!item) {
      day.focus();
      return;
    }
    setText(byId("artifact"), `${item.kind} ${item.artifact_id}`);
    byId("priority").hidden = !item.priority_slice;
    byId("random").hidden = !item.random_slice;
    setText(
      byId("reference"),
      item.external_ref || item.artifact_id
    );
    setText(
      byId("evidence"),
      item.evidence_refs.join(", ") || "None recorded"
    );
    setText(
      byId("rules"),
      `${item.rules_verdict} (${item.rules_reason})`
    );
    byId("accept").checked = true;
    byId("reason").value = "accepted";
    byId("artifact").focus();
  }
  async function openAssignments(event) {
    event.preventDefault();
    const form = event.currentTarget;
    const button = form.querySelector("button");
    if (button) button.disabled = true;
    byId("assignment").hidden = true;
    const credentials = {
      token: byId("token").value || session?.token || "",
      tenant: byId("tenant").value,
      day: day.value
    };
    try {
      const query = new URLSearchParams({
        tenant: credentials.tenant,
        day: credentials.day
      });
      assignments = await request(
        `/v1/quality/queue?${query.toString()}`,
        credentials
      );
      session = credentials;
      byId("token").value = "";
      byId("token").required = false;
      render();
    } catch (error) {
      setText(
        byId("status"),
        error instanceof Error ? error.message : String(error)
      );
      byId("token").focus();
    } finally {
      if (button) button.disabled = false;
    }
  }
  async function submitReview(event) {
    event.preventDefault();
    const button = byId("save");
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
        reason: byId("reason").value
      });
      if (session === previous && assignments[0] === item) {
        assignments.shift();
        render();
      }
    } catch (error) {
      const message = error instanceof HttpError && error.status === 409 ? "This assignment already has a verdict. Reload assignments." : error instanceof Error ? error.message : String(error);
      setText(byId("status"), message);
    } finally {
      button.disabled = false;
    }
  }
  byId("open").addEventListener("submit", (event) => {
    void openAssignments(event);
  });
  byId("decision").addEventListener("change", () => {
    byId("reason").value = decision() === "pass" ? "accepted" : "";
  });
  byId("review").addEventListener("submit", (event) => {
    void submitReview(event);
  });
})();

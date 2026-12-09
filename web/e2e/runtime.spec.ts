import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

import type { components } from "../src/generated/job-api";
import type { OpsSnapshot } from "../src/generated/runtime/OpsSnapshot";

type ApprovalSummary = components["schemas"]["ApprovalSummary"];
type ApprovalRecord = components["schemas"]["ApprovalRecord"];

const createdAt = "2026-12-08T12:00:00Z";
const expiresAt = "2026-12-09T12:00:00Z";
const jobId = "22222222-2222-4222-8222-222222222222";
const approvalId = "11111111-1111-4111-8111-111111111111";

const summary: ApprovalSummary = {
  id: approvalId,
  job_id: jobId,
  tenant_id: "acme",
  mode: "single",
  requested_by: { sub: "user-1", iss: null },
  item_count: 1,
  created_at: createdAt,
  expires_at: expiresAt,
};

const record: ApprovalRecord = {
  request: {
    id: approvalId,
    job_id: jobId,
    tenant_id: "acme",
    mode: "single",
    manifest_hash: "a".repeat(64),
    request_hash: "b".repeat(64),
    requested_by: { sub: "user-1", iss: null },
    created_at: createdAt,
    expires_at: expiresAt,
  },
  items: [
    {
      action: {
        id: "action-1",
        job_id: jobId,
        step_id: "step-1",
        action_index: 0,
        tool_name: "send_email",
        arguments: {},
        target: "customer@example.com",
        risk_classes: ["external_cost"],
        payload_hash: "c".repeat(64),
        policy_version: "v1",
        created_at: createdAt,
      },
      item_index: 0,
    },
  ],
  decision: null,
  item_decisions: [],
  consumptions: [],
  events: [],
};

const ops: OpsSnapshot = {
  generated_at: new Date().toISOString(),
  environment: "development",
  worker: {
    heartbeat_age_seconds: 1.5,
    stale_after_seconds: 600,
    ready: true,
  },
  jobs: {
    counts: {
      queued: 3,
      running: 1,
      awaiting_approval: 2,
      succeeded: 10,
      failed: 1,
      cancelled: 0,
      expired: 0,
      retrying: 1,
      active_tenants: 2,
      saturated_tenants: 0,
    },
    oldest_queued_seconds: 12,
    oldest_runnable_seconds: 4,
  },
  approvals: {
    pending: 2,
    expiring_within_hour: 1,
  },
};

async function mockOps(page: Page): Promise<void> {
  await page.route("**/runtime/ops/summary", (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify(ops),
    }),
  );
}

test("runtime approval console loads the queue and opens a record", async ({
  page,
}) => {
  await mockOps(page);
  await page.route(/\/runtime\/approvals\?limit=100$/, (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify([summary]),
    }),
  );
  await page.route(/\/runtime\/jobs\/[^/]+\/approvals$/, (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify([record]),
    }),
  );

  await page.goto("/runtime/dashboard");
  await page.getByLabel("Bearer token").fill("test-token");
  await page.getByRole("button", { name: "Use token" }).click();

  await expect(page.locator("#queue-body")).toContainText("Queued");
  await expect(page.locator("#queue-body")).toContainText("Awaiting approval");
  await expect(page.locator("#queue-body")).toContainText("Worker heartbeat");
  await expect(page.locator("#pending tbody tr")).toHaveCount(1);
  await page.getByRole("button", { name: /job 22222222/ }).click();

  await expect(page.locator("#detail")).toContainText("send_email");
  await expect(page.locator("#detail")).toContainText("customer@example.com");
  await expect(page.locator("#detail")).toContainText("external_cost");
  await expect(page.getByRole("button", { name: "Allow" })).toBeEnabled();

  const results = await new AxeBuilder({ page }).analyze();
  expect(results.violations).toEqual([]);
});

test("an approval decision refreshes the queue and keeps the success message", async ({
  page,
}) => {
  await mockOps(page);
  await page.route(/\/runtime\/approvals\?limit=100$/, (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify([summary]),
    }),
  );
  await page.route(/\/runtime\/jobs\/[^/]+\/approvals$/, (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify([record]),
    }),
  );

  let decisionBody: unknown;
  await page.route(/\/runtime\/approvals\/[^/]+\/decision$/, async (route) => {
    decisionBody = route.request().postDataJSON();
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ decided: true }),
    });
  });

  await page.goto("/runtime/dashboard");
  await page.getByLabel("Bearer token").fill("test-token");
  await page.getByRole("button", { name: "Use token" }).click();
  await page.getByRole("button", { name: /job 22222222/ }).click();

  await page.getByRole("button", { name: "Allow" }).click();
  await expect(page.getByLabel(/Reason/)).toBeVisible();

  const formResults = await new AxeBuilder({ page }).analyze();
  expect(formResults.violations).toEqual([]);

  await page.getByLabel(/Reason/).fill("reviewed");
  await page.getByRole("button", { name: "Confirm" }).click();

  await expect(page.locator("#banner")).toHaveText("Approval allowed.");
  await expect(page.locator("#detail")).toContainText(
    "Select a pending approval.",
  );
  expect(decisionBody).toMatchObject({
    decision: "allow",
    reason: "reviewed",
  });
});

test("dark mode remains accessible", async ({ page }) => {
  await mockOps(page);
  await page.emulateMedia({ colorScheme: "dark" });
  await page.route(/\/runtime\/approvals\?limit=100$/, (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify([summary]),
    }),
  );
  await page.route(/\/runtime\/jobs\/[^/]+\/approvals$/, (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify([record]),
    }),
  );

  await page.goto("/runtime/dashboard");
  await page.getByLabel("Bearer token").fill("test-token");
  await page.getByRole("button", { name: "Use token" }).click();
  await page.getByRole("button", { name: /job 22222222/ }).click();

  const results = await new AxeBuilder({ page }).analyze();
  expect(results.violations).toEqual([]);
});

test("a failed queue request stays visible and leaves the token available", async ({
  page,
}) => {
  await mockOps(page);
  await page.route(/\/runtime\/approvals\?limit=100$/, (route) =>
    route.fulfill({
      status: 401,
      contentType: "application/json",
      body: JSON.stringify({ code: "unauthorized", message: "bad token" }),
    }),
  );

  await page.goto("/runtime/dashboard");
  await page.getByLabel("Bearer token").fill("bad-token");
  await page.getByRole("button", { name: "Use token" }).click();

  await expect(page.locator("#banner")).toContainText("bad token");
  await expect(page.getByLabel("Bearer token")).toBeVisible();
});

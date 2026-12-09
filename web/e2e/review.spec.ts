import AxeBuilder from "@axe-core/playwright";
import { expect, test } from "@playwright/test";

const assignment = {
  artifact_id: "artifact-1234",
  external_ref: "invoice-42",
  kind: "summary",
  priority_slice: true,
  random_slice: false,
  rules_verdict: "pass",
  rules_reason: "matches_reference",
  evidence_refs: ["ledger-1", "ledger-2"],
};

test("quality review loads an assignment and records a verdict", async ({
  page,
}) => {
  await page.route("**/v1/quality/queue*", (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify([assignment]),
    }),
  );
  await page.route("**/v1/quality/review", (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ recorded: true }),
    }),
  );

  await page.goto("/quality/review");
  await page.getByLabel("Admin token").fill("test-token");
  await page.getByLabel("Tenant").fill("acme");
  await page.getByRole("button", { name: "Load assignments" }).click();

  await expect(
    page.getByRole("heading", { name: "summary artifact-1234" }),
  ).toBeVisible();
  await expect(page.locator("#reference")).toHaveText("invoice-42");
  await expect(page.locator("#evidence")).toHaveText("ledger-1, ledger-2");
  await expect(page.locator("#rules")).toHaveText("pass (matches_reference)");

  await page.getByRole("button", { name: "Save and next" }).click();
  await expect(page.locator("#status")).toHaveText("All assignments reviewed.");

  const results = await new AxeBuilder({ page }).analyze();
  expect(results.violations).toEqual([]);
});

test("a rejected token keeps the form available", async ({ page }) => {
  await page.route("**/v1/quality/queue*", (route) =>
    route.fulfill({
      status: 401,
      contentType: "application/json",
      body: JSON.stringify({ error: { message: "unauthorized" } }),
    }),
  );

  await page.goto("/quality/review");
  await page.getByLabel("Admin token").fill("bad-token");
  await page.getByLabel("Tenant").fill("acme");
  await page.getByRole("button", { name: "Load assignments" }).click();

  await expect(page.getByLabel("Admin token")).toBeVisible();
  await expect(page.locator("#status")).toContainText("unauthorized");
});

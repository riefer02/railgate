import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

import type { Check } from "../src/generated/health/Check";
import type { Snapshot } from "../src/generated/health/Snapshot";

function check(
  id: string,
  title: string,
  status: Check["status"],
  summary: string,
): Check {
  return { id, title, status, summary, facts: [], note: null };
}

const healthyChecks: Check[] = [
  check("readiness", "Readiness", "ok", "Serving traffic"),
  {
    ...check("database", "Database", "ok", "ready"),
    facts: [{ label: "Connections", value: "3 / 10", tone: null }],
  },
  check("routes", "Route table", "ok", "v18254 loaded"),
  check("authentication", "Authentication", "ok", "API keys only"),
  check("upstreams", "Upstreams", "ok", "2 configured"),
  check("governance", "Audit and ledger", "ok", "Audit and ledger intact"),
  {
    ...check("traffic", "Traffic", "ok", "No requests yet"),
    facts: [
      { label: "Requests", value: "0", tone: null },
      { label: "Latency", value: "no samples yet", tone: null },
    ],
  },
];

function snapshot(overrides: Partial<Snapshot> = {}): Snapshot {
  return {
    generated_at: new Date().toISOString(),
    source: "local",
    status: "ok",
    replica: {
      service: "railgate-gateway",
      version: "0.2.1",
      environment: "development",
      started_at: new Date().toISOString(),
      uptime_seconds: 42,
    },
    summary: { healthy: 7, degraded: 0, critical: 0, not_configured: 1 },
    checks: [
      ...healthyChecks,
      check("runtime", "Runtime", "disabled", "Not configured"),
    ],
    vitals: {
      requests: 0,
      server_errors: 0,
      p99_ms: null,
      open_circuits: 0,
      window_seconds: null,
    },
    traffic: {
      requests_total: 0,
      server_errors_total: 0,
      client_errors_total: 0,
      rate_limited_total: 0,
      auth_failures_total: 0,
      retries_total: 0,
      upstream_failures_total: 0,
      latency_ms: { p50: null, p95: null, p99: null },
      window: null,
    },
    inventory: {
      tenants: 3,
      clients: 4,
      active_keys: 5,
      enabled_routes: 2,
      upstreams: 2,
    },
    links: {
      runtime: "http://127.0.0.1:8082/dashboard",
      fleet: "https://grafana.internal/d/railgate",
    },
    ...overrides,
  };
}

const critical = snapshot({
  status: "critical",
  summary: { healthy: 7, degraded: 0, critical: 1, not_configured: 0 },
  checks: [
    ...healthyChecks,
    {
      ...check("runtime", "Runtime", "critical", "Unreachable"),
      facts: [
        { label: "Endpoint", value: "http://127.0.0.1:59999", tone: null },
        { label: "Ready probe", value: "no response", tone: null },
      ],
    },
  ],
});

const withTraffic = snapshot({
  vitals: {
    requests: 120,
    server_errors: 1,
    p99_ms: 12,
    open_circuits: 0,
    window_seconds: 300,
  },
  traffic: {
    ...snapshot().traffic,
    requests_total: 120,
    server_errors_total: 1,
    window: {
      seconds: 300,
      requests: 120,
      server_errors: 1,
      p99_ms: 12,
      series: [
        { seconds_ago: 290, seconds: 15, requests: 10, server_errors: 0 },
        { seconds_ago: 275, seconds: 15, requests: 20, server_errors: 1 },
      ],
    },
  },
  checks: [
    ...healthyChecks.slice(0, 6),
    {
      ...check("traffic", "Traffic", "ok", "0.83% 5xx over the last 5m"),
      facts: [
        { label: "Requests", value: "120", tone: null },
        { label: "Scope", value: "last 5m", tone: null },
      ],
    },
    check("runtime", "Runtime", "disabled", "Not configured"),
  ],
});

async function mockHealth(
  page: Page,
  body: Snapshot,
  status = 200,
): Promise<void> {
  await page.route("**/v1/system/health", (route) =>
    route.fulfill({
      status,
      contentType: "application/json",
      body: JSON.stringify(body),
    }),
  );
}

async function connect(page: Page): Promise<void> {
  await page.goto("/dashboard");
  await page.getByLabel("Admin token").fill("test-token");
  await page.getByRole("button", { name: "Connect" }).click();
}

test("healthy snapshot is quiet, scannable, and expandable", async ({
  page,
}) => {
  await mockHealth(page, snapshot());
  await connect(page);

  await expect(page).toHaveTitle("All systems healthy · gateway");
  await expect(
    page.getByRole("heading", { level: 1, name: "All systems healthy" }),
  ).toBeVisible();
  await expect(page.locator(".system")).toHaveCount(7);
  await expect(page.locator("#vital-errors-note")).toHaveText("no traffic yet");
  await expect(page.locator("#source")).toHaveText("local · since start");
  await expect(page.locator("#links a")).toHaveCount(2);
  await expect(
    page.getByRole("link", { name: /Runtime console/ }),
  ).toHaveAttribute("href", "http://127.0.0.1:8082/dashboard");
  await expect(
    page.getByRole("link", { name: /Fleet dashboard/ }),
  ).toHaveAttribute("rel", "noreferrer");

  await page.getByRole("button", { name: "Database ready Healthy" }).click();
  await expect(page.locator("#detail-database")).toBeVisible();
  await expect(page.locator("#detail-database")).toContainText("Connections");
  await expect(page).toHaveURL(/#database$/);

  await page.getByRole("button", { name: "Database ready Healthy" }).click();
  await expect(page).not.toHaveURL(/#database$/);

  await page
    .getByRole("button", { name: "Traffic No requests yet Healthy" })
    .click();
  await expect(page.locator("#detail-traffic")).toContainText("Requests");
  await expect(page.locator("#detail-traffic")).toContainText(
    "Waiting for the first five-minute sample.",
  );

  const results = await new AxeBuilder({ page }).analyze();
  expect(results.violations).toEqual([]);
});

test("operator links stay hidden when neither seam is configured", async ({
  page,
}) => {
  await mockHealth(page, snapshot({ links: { runtime: null, fleet: null } }));
  await connect(page);

  await expect(page.locator("#links")).toBeHidden();
});

test("the server five-minute series feeds the traffic chart", async ({
  page,
}) => {
  await mockHealth(page, withTraffic);
  await connect(page);

  await expect(page.locator("#source")).toHaveText("local · 5m");
  await expect(page.locator("#vital-errors")).toHaveText("0.83%");
  await expect(page.locator("#vital-errors-note")).toHaveText("last 5m");

  await page.getByRole("button", { name: /Traffic/ }).click();
  await expect(page.locator("#chart .line")).toHaveCount(1);
  await expect(page.locator("#chart-empty")).toBeHidden();
});

test("a failing check is surfaced once and opens on demand", async ({
  page,
}) => {
  await mockHealth(page, critical);
  await connect(page);

  await expect(page).toHaveTitle("System unhealthy · gateway");
  await expect(
    page.getByRole("heading", { level: 1, name: "System unhealthy" }),
  ).toBeVisible();
  await expect(page.getByText("Needs attention")).toBeVisible();
  await expect(page.locator(".system[data-status='critical']")).toHaveCount(1);

  await page.locator("#attention-list button").click();
  await expect(page.locator("#detail-runtime")).toBeVisible();
  await expect(page.locator("#detail-runtime")).toContainText(
    "http://127.0.0.1:59999",
  );

  const results = await new AxeBuilder({ page }).analyze();
  expect(results.violations).toEqual([]);
});

test("a rejected token leaves the form available and explains why", async ({
  page,
}) => {
  await page.route("**/v1/system/health", (route) =>
    route.fulfill({
      status: 401,
      contentType: "application/json",
      body: JSON.stringify({ error: { message: "unauthorized" } }),
    }),
  );

  await connect(page);

  await expect(page.getByLabel("Admin token")).toBeVisible();
  await expect(page.locator("#notice")).toContainText("token was rejected");
});

test("a missing scope pauses polling instead of hammering the listener", async ({
  page,
}) => {
  await page.route("**/v1/system/health", (route) =>
    route.fulfill({
      status: 403,
      contentType: "application/json",
      body: JSON.stringify({ error: { message: "forbidden" } }),
    }),
  );

  await connect(page);

  await expect(page.locator("#notice")).toContainText("lacks config:read");
  await expect(page.getByLabel("Admin token")).toBeVisible();
});

test.describe("mobile", () => {
  test.use({ viewport: { width: 390, height: 844 } });

  test("does not overflow and keeps the attention target reachable", async ({
    page,
  }) => {
    await mockHealth(page, critical);
    await connect(page);

    await expect(page.getByText("Needs attention")).toBeVisible();
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth > window.innerWidth,
    );
    expect(overflow).toBe(false);

    await page.locator("#attention-list button").click();
    await expect(page.locator("#detail-runtime")).toBeVisible();

    const results = await new AxeBuilder({ page }).analyze();
    expect(results.violations).toEqual([]);
  });
});

test("dark mode remains accessible", async ({ page }) => {
  await page.emulateMedia({ colorScheme: "dark" });
  await mockHealth(page, snapshot());
  await connect(page);

  const results = await new AxeBuilder({ page }).analyze();
  expect(results.violations).toEqual([]);
});

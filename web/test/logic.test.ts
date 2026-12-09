import { describe, expect, it } from "vitest";

import {
  attentionChecks,
  chartGeometry,
  errorRatio,
  errorTone,
  formatMs,
  formatNumber,
  formatPercent,
  formatUptime,
  formatWindow,
  heroCopy,
  rateBetween,
  seriesRates,
  trafficStats,
  visibleChecks,
} from "../src/gateway/logic";
import type { Check } from "../src/generated/health/Check";
import type { Summary } from "../src/generated/health/Summary";
import type { Traffic } from "../src/generated/health/Traffic";
import type { Vitals } from "../src/generated/health/Vitals";

function check(
  id: string,
  status: Check["status"],
  summary = "summary",
): Check {
  return { id, title: id, status, summary, facts: [], note: null };
}

function summary(overrides: Partial<Summary> = {}): Summary {
  return {
    healthy: 7,
    degraded: 0,
    critical: 0,
    not_configured: 0,
    ...overrides,
  };
}

function vitals(overrides: Partial<Vitals> = {}): Vitals {
  return {
    requests: 0,
    server_errors: 0,
    p99_ms: null,
    open_circuits: 0,
    window_seconds: null,
    ...overrides,
  };
}

function traffic(overrides: Partial<Traffic> = {}): Traffic {
  return {
    requests_total: 0,
    server_errors_total: 0,
    client_errors_total: 0,
    rate_limited_total: 0,
    auth_failures_total: 0,
    retries_total: 0,
    upstream_failures_total: 0,
    latency_ms: { p50: null, p95: null, p99: null },
    window: null,
    ...overrides,
  };
}

describe("hero copy", () => {
  it("says all systems healthy when idle", () => {
    expect(heroCopy("ok", summary())).toEqual({
      title: "All systems healthy",
      detail: "All 7 systems are healthy. No action needed.",
    });
  });

  it("names the critical and degraded counts", () => {
    expect(
      heroCopy("critical", summary({ healthy: 5, degraded: 1, critical: 1 })),
    ).toEqual({
      title: "System unhealthy",
      detail: "1 of 7 systems is critical, 1 is degraded.",
    });
  });

  it("handles plural degraded systems", () => {
    expect(heroCopy("degraded", summary({ healthy: 5, degraded: 2 }))).toEqual({
      title: "System degraded",
      detail: "2 of 7 systems are degraded.",
    });
  });
});

describe("numbers", () => {
  it("does not turn an unknown value into zero", () => {
    expect(formatNumber(null)).toBe("—");
    expect(formatNumber(undefined)).toBe("—");
    expect(formatPercent(null)).toBe("—");
    expect(formatMs(null)).toBe("—");
    expect(formatMs(Number.NaN)).toBe("—");
  });

  it("formats finite values", () => {
    expect(formatNumber(1545)).toBe("1,545");
    expect(formatPercent(0.1234)).toBe("12.34%");
    expect(formatMs(14.25)).toBe("14.3 ms");
  });

  it("formats uptime at useful scales", () => {
    expect(formatUptime(3)).toBe("3s");
    expect(formatUptime(90)).toBe("1m");
    expect(formatUptime(7200)).toBe("2h 0m");
    expect(formatUptime(90061)).toBe("1d 1h");
  });

  it("labels a sampled traffic window honestly", () => {
    expect(formatWindow(null)).toBe("since start");
    expect(formatWindow(45)).toBe("45s");
    expect(formatWindow(300)).toBe("5m");
    expect(formatWindow(7_200)).toBe("2h");
  });
});

describe("traffic status", () => {
  it("uses the same thresholds as the alert intent", () => {
    expect(errorTone(0.005)).toBeNull();
    expect(errorTone(0.02)).toBe("degraded");
    expect(errorTone(0.06)).toBe("critical");
  });

  it("does not divide by zero", () => {
    expect(errorRatio(vitals())).toBe(0);
    expect(errorRatio(vitals({ requests: 100, server_errors: 5 }))).toBe(0.05);
  });

  it("omits latency from the detail when there is no traffic", () => {
    expect(trafficStats(traffic()).map(([label]) => label)).toEqual([
      "4xx",
      "429",
      "Auth failures",
      "Retries",
      "Upstream 5xx",
    ]);

    expect(
      trafficStats(
        traffic({
          requests_total: 10,
          latency_ms: { p50: 1, p95: 2, p99: 3 },
        }),
      ).map(([label]) => label),
    ).toContain("p99");
  });
});

describe("check selection", () => {
  it("hides disabled checks from the systems list", () => {
    expect(
      visibleChecks([
        check("a", "ok"),
        check("b", "disabled"),
        check("c", "critical"),
      ]).map((entry) => entry.id),
    ).toEqual(["a", "c"]);
  });

  it("puts critical attention before degraded and excludes healthy", () => {
    expect(
      attentionChecks([
        check("a", "ok"),
        check("b", "degraded"),
        check("c", "disabled"),
        check("d", "critical"),
      ]).map((entry) => entry.id),
    ).toEqual(["d", "b"]);
  });
});

describe("traffic samples", () => {
  it("computes a rate between two cumulative samples", () => {
    expect(rateBetween({ at: 1_000, requests: 10 }, 30, 6_000)).toBe(4);
  });

  it("refuses a counter reset or a non-advancing clock", () => {
    expect(rateBetween({ at: 1_000, requests: 30 }, 10, 6_000)).toBeNull();
    expect(rateBetween({ at: 1_000, requests: 10 }, 30, 1_000)).toBeNull();
  });
});

describe("server traffic series", () => {
  it("turns interval counts into requests per second", () => {
    const rates = seriesRates([
      { seconds_ago: 20, seconds: 10, requests: 5, server_errors: 0 },
      { seconds_ago: 10, seconds: 10, requests: 20, server_errors: 1 },
    ]);

    expect(rates.map((point) => point.value)).toEqual([0.5, 2]);
  });
});

describe("chart geometry", () => {
  it("waits for two samples", () => {
    expect(chartGeometry([{ at: 1, value: 1 }])).toBeNull();
  });

  it("shows an empty state instead of a zero line", () => {
    expect(
      chartGeometry([
        { at: 1, value: 0 },
        { at: 2, value: 0 },
      ]),
    ).toBeNull();
  });

  it("returns a line and an area for real traffic", () => {
    const geometry = chartGeometry([
      { at: 1, value: 1 },
      { at: 2, value: 4 },
    ]);

    expect(geometry).not.toBeNull();
    expect(geometry?.peak).toBe(4);
    expect(geometry?.line).toMatch(/^M/);
    expect(geometry?.area).toContain("Z");
  });
});

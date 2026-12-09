// Pure functions behind the dashboard. Keeping them out of the DOM entry makes
// the decisions testable without a browser: thresholds, copy, formatting, and
// chart geometry are all covered by Vitest.

import type { Check } from "../generated/health/Check";
import type { OverallStatus } from "../generated/health/OverallStatus";
import type { Status } from "../generated/health/Status";
import type { Summary } from "../generated/health/Summary";
import type { Traffic } from "../generated/health/Traffic";
import type { TrafficPoint } from "../generated/health/TrafficPoint";
import type { Vitals } from "../generated/health/Vitals";

export const STATUS_LABEL: Record<Status, string> = {
  ok: "Healthy",
  degraded: "Degraded",
  critical: "Unhealthy",
  disabled: "Off",
};

export const TITLE: Record<OverallStatus, string> = {
  ok: "All systems healthy",
  degraded: "System degraded",
  critical: "System unhealthy",
};

export function rank(status: Status): number {
  if (status === "critical") return 2;
  if (status === "degraded") return 1;
  return 0;
}

export interface HeroCopy {
  title: string;
  detail: string;
}

export function heroCopy(status: OverallStatus, summary: Summary): HeroCopy {
  const { healthy, degraded, critical } = summary;
  const checked = healthy + degraded + critical;

  if (status === "critical") {
    const criticalVerb = critical === 1 ? "is" : "are";
    const degradedPart =
      degraded > 0
        ? `, ${degraded} ${degraded === 1 ? "is" : "are"} degraded`
        : "";
    return {
      title: TITLE.critical,
      detail: `${critical} of ${checked} systems ${criticalVerb} critical${degradedPart}.`,
    };
  }

  if (status === "degraded") {
    return {
      title: TITLE.degraded,
      detail: `${degraded} of ${checked} systems ${degraded === 1 ? "is" : "are"} degraded.`,
    };
  }

  return {
    title: TITLE.ok,
    detail: `All ${checked} systems are healthy. No action needed.`,
  };
}

export function errorRatio(vitals: Vitals): number {
  if (vitals.requests <= 0) return 0;
  return vitals.server_errors / vitals.requests;
}

export function formatWindow(seconds: number | null): string {
  if (seconds === null) return "since start";
  if (seconds < 60) return `${seconds}s`;
  if (seconds < 3_600) return `${Math.floor(seconds / 60)}m`;
  return `${Math.floor(seconds / 3_600)}h`;
}

export type Tone = "degraded" | "critical" | null;

export function errorTone(ratio: number): Tone {
  if (ratio > 0.05) return "critical";
  if (ratio > 0.01) return "degraded";
  return null;
}

export function visibleChecks(checks: Check[]): Check[] {
  return checks.filter((check) => check.status !== "disabled");
}

export function attentionChecks(checks: Check[]): Check[] {
  return checks
    .filter(
      (check) => check.status === "critical" || check.status === "degraded",
    )
    .sort((left, right) => rank(right.status) - rank(left.status));
}

export function trafficStats(traffic: Traffic): Array<[string, string]> {
  const values: Array<[string, string]> = [];

  if (traffic.requests_total > 0) {
    values.push(
      ["p50", formatMs(traffic.latency_ms.p50)],
      ["p95", formatMs(traffic.latency_ms.p95)],
      ["p99", formatMs(traffic.latency_ms.p99)],
    );
  }

  values.push(
    ["4xx", formatNumber(traffic.client_errors_total)],
    ["429", formatNumber(traffic.rate_limited_total)],
    ["Auth failures", formatNumber(traffic.auth_failures_total)],
    ["Retries", formatNumber(traffic.retries_total)],
    ["Upstream 5xx", formatNumber(traffic.upstream_failures_total)],
  );

  return values;
}

export interface Sample {
  at: number;
  requests: number;
}

export function rateBetween(
  previous: Sample,
  requests: number,
  now: number,
): number | null {
  const elapsed = (now - previous.at) / 1000;
  if (elapsed <= 0 || requests < previous.requests) return null;
  return (requests - previous.requests) / elapsed;
}

export interface RatePoint {
  at: number;
  value: number;
}

export interface ChartGeometry {
  line: string;
  area: string;
  peak: number;
}

export function seriesRates(series: TrafficPoint[]): RatePoint[] {
  return series.map((point) => ({
    at: -point.seconds_ago,
    value: point.requests / Math.max(point.seconds, 1),
  }));
}

export function chartGeometry(
  rates: RatePoint[],
  width = 600,
  height = 140,
  padding = 8,
): ChartGeometry | null {
  if (rates.length < 2) return null;

  const peak = Math.max(...rates.map((point) => point.value));
  if (!(peak > 0)) return null;

  const max = Math.max(1, peak);
  const oldest = Math.min(...rates.map((point) => point.at));
  const newest = Math.max(...rates.map((point) => point.at));
  const span = newest - oldest;
  if (span <= 0) return null;

  const coordinates: Array<[number, number]> = rates.map((point) => [
    padding + ((point.at - oldest) / span) * (width - padding * 2),
    height - padding - (point.value / max) * (height - padding * 2),
  ]);

  const line = coordinates
    .map(
      ([x, y], index) =>
        `${index === 0 ? "M" : "L"}${x.toFixed(1)} ${y.toFixed(1)}`,
    )
    .join(" ");

  const first = coordinates[0];
  const last = coordinates[coordinates.length - 1];
  if (!first || !last) return null;

  const area = `${line} L${last[0].toFixed(1)} ${height - padding} L${first[0].toFixed(1)} ${height - padding} Z`;

  return { line, area, peak };
}

export function formatNumber(value: number | null | undefined): string {
  if (value === null || value === undefined) return "—";
  if (!Number.isFinite(value)) return "—";
  // The rest of the page is English copy; keep grouping deterministic across
  // developer machines and CI rather than inheriting the test host's locale.
  return new Intl.NumberFormat("en-US", {
    maximumFractionDigits: 0,
  }).format(value);
}

export function formatPercent(value: number | null | undefined): string {
  if (value === null || value === undefined) return "—";
  if (!Number.isFinite(value)) return "—";
  return `${(value * 100).toFixed(2)}%`;
}

export function formatMs(value: number | null | undefined): string {
  if (value === null || value === undefined) return "—";
  if (!Number.isFinite(value)) return "—";
  return `${value.toFixed(1)} ms`;
}

export function formatUptime(seconds: number): string {
  const total = Math.max(0, seconds || 0);
  const days = Math.floor(total / 86400);
  const hours = Math.floor((total % 86400) / 3600);
  const minutes = Math.floor((total % 3600) / 60);

  if (days > 0) return `${days}d ${hours}h`;
  if (hours > 0) return `${hours}h ${minutes}m`;
  if (minutes > 0) return `${minutes}m`;
  return `${Math.floor(total)}s`;
}

import { useState } from "react";
import { Link } from "react-router";
import { useQuery } from "@tanstack/react-query";
import clsx from "clsx";
import { EmptyState, PageShell, Spinner } from "@/shared/ui";
import { useDocumentVisible } from "@/shared/hooks/useDocumentVisible";
import { fetchSpeed, SPEED_WINDOWS, type SpeedResponse, type SpeedWindow } from "@/shared/api/speed";
import {
  exemplarRows,
  formatCount,
  formatMs,
  formatVital,
  sloTiles,
  sortRoutes,
  waterfallBars,
  type RouteSort,
} from "./speedModel";
import "./SpeedPage.css";

// The report is per-minute rollups from speed.db, so nothing on it changes
// faster than once a minute; a 30 s refetch while the tab is visible keeps it
// current without a stream. Paused while hidden.
const SPEED_REFRESH_MS = 30_000;

export function SpeedReport({ report }: { report: SpeedResponse }) {
  const [routeSort, setRouteSort] = useState<RouteSort>("volume");
  const tiles = sloTiles(report.slos);
  const bars = waterfallBars(report.waterfall);
  const routes = sortRoutes(report.routes, routeSort);
  const exemplars = exemplarRows(report.exemplars);
  const writer = report.catalog_writer;

  return (
    <>
      {!report.ledger.available && (
        <p className="speed-note" role="status">
          This runtime keeps no speed ledger (its catalog is not file-backed), so every number below is empty.
        </p>
      )}

      <section className="speed-section" aria-labelledby="speed-slos">
        <h2 id="speed-slos" className="speed-section-title">Targets</h2>
        <ul className="speed-tiles" data-testid="speed-slo-tiles">
          {tiles.map((tile) => (
            <li key={tile.id} className={clsx("speed-tile", `speed-tile--${tile.tone}`)} title={tile.description} data-testid={`speed-slo-${tile.id}`}>
              <span className="speed-tile-title">
                {tile.title}
                {tile.diagnostic && <span className="speed-tag">diagnostic</span>}
              </span>
              <span className="speed-tile-value">{tile.value}</span>
              <span className="speed-tile-meta">
                {tile.percentile} target {tile.target} · {tile.samples}
              </span>
              <span className="speed-tile-status">{tile.statusLabel}</span>
            </li>
          ))}
        </ul>
      </section>

      <section className="speed-section" aria-labelledby="speed-waterfall">
        <h2 id="speed-waterfall" className="speed-section-title">Propagation, machine to paint</h2>
        <p className="speed-section-note">Each hop on its own: the solid part is p50, the lighter extension p95. Hops do not add up to an end-to-end percentile.</p>
        <ol className="speed-waterfall" data-testid="speed-waterfall">
          {bars.map((bar) => (
            <li key={bar.hop} className="speed-hop">
              <span className="speed-hop-title" title={bar.source}>
                {bar.title}
                {bar.diagnostic && <span className="speed-tag">diagnostic</span>}
              </span>
              <span className="speed-hop-track" aria-hidden="true">
                <span className="speed-hop-p95" style={{ width: `${bar.p95Pct}%` }} />
                <span className="speed-hop-p50" style={{ width: `${bar.p50Pct}%` }} />
              </span>
              <span className="speed-hop-values">
                {bar.hasData ? `${bar.p50} / ${bar.p95}` : "no data"}
                {bar.samples && <span className="speed-muted"> · {bar.samples}</span>}
              </span>
            </li>
          ))}
        </ol>
      </section>

      <section className="speed-section" aria-labelledby="speed-routes">
        <div className="speed-section-head">
          <h2 id="speed-routes" className="speed-section-title">Routes</h2>
          <div className="speed-segmented" role="group" aria-label="Sort routes">
            {(["volume", "p95"] as const).map((sort) => (
              <button key={sort} type="button" className={clsx("speed-segment", routeSort === sort && "speed-segment--on")} aria-pressed={routeSort === sort} onClick={() => setRouteSort(sort)}>
                {sort === "volume" ? "By volume" : "By p95"}
              </button>
            ))}
          </div>
        </div>
        {routes.length === 0 ? (
          <p className="speed-muted">No requests in this window.</p>
        ) : (
          <table className="speed-table" data-testid="speed-routes">
            <thead>
              <tr>
                <th>Route</th>
                <th className="speed-num">per min</th>
                <th className="speed-num">errors</th>
                <th className="speed-num">p50</th>
                <th className="speed-num">p95</th>
                <th className="speed-num">p99</th>
              </tr>
            </thead>
            <tbody>
              {routes.map((route) => (
                <tr key={`${route.method} ${route.route}`}>
                  <td className="speed-route">
                    <span className="speed-method">{route.method}</span> {route.route}
                  </td>
                  <td className="speed-num">{route.rate_per_min < 0.1 ? "<0.1" : route.rate_per_min.toFixed(1)}</td>
                  <td className={clsx("speed-num", route.error_pct > 0 && "speed-bad")}>{route.error_pct > 0 ? `${route.error_pct.toFixed(1)}%` : "0"}</td>
                  <td className="speed-num">{formatMs(route.p50_ms)}</td>
                  <td className="speed-num">{formatMs(route.p95_ms)}</td>
                  <td className="speed-num">{formatMs(route.p99_ms)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </section>

      <div className="speed-columns">
        <section className="speed-section" aria-labelledby="speed-slowest">
          <h2 id="speed-slowest" className="speed-section-title">Slowest</h2>
          {exemplars.length === 0 ? (
            <p className="speed-muted">No slow samples kept in this window.</p>
          ) : (
            <table className="speed-table" data-testid="speed-exemplars">
              <tbody>
                {exemplars.map((row) => (
                  <tr key={row.key}>
                    <td className="speed-num">{row.value}</td>
                    <td>{row.what}</td>
                    <td>{row.href ? <Link to={row.href}>{row.refLabel}</Link> : <span className="speed-muted">{row.refLabel}</span>}</td>
                    <td className="speed-muted">{row.at.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </section>

        <section className="speed-section" aria-labelledby="speed-vitals">
          <h2 id="speed-vitals" className="speed-section-title">Web vitals</h2>
          <table className="speed-table" data-testid="speed-vitals">
            <thead>
              <tr>
                <th>Vital</th>
                <th className="speed-num">p50</th>
                <th className="speed-num">p75</th>
                <th className="speed-num">p95</th>
                <th className="speed-num">loads</th>
              </tr>
            </thead>
            <tbody>
              {report.web_vitals.map((vital) => (
                <tr key={vital.name}>
                  <td>{vital.name}</td>
                  <td className="speed-num">{formatVital(vital.p50, vital.unit)}</td>
                  <td className="speed-num">{formatVital(vital.p75, vital.unit)}</td>
                  <td className="speed-num">{formatVital(vital.p95, vital.unit)}</td>
                  <td className="speed-num">{formatCount(vital.n)}</td>
                </tr>
              ))}
            </tbody>
          </table>

          <h2 className="speed-section-title speed-section-title--spaced">Catalog writer</h2>
          {!writer.available ? (
            <p className="speed-muted">catalogd did not answer for its writer stats.</p>
          ) : (
            <>
              <dl className="speed-facts" data-testid="speed-writer">
                <dt>Queue now</dt>
                <dd>
                  {writer.depth ?? 0} of {writer.max_depth ?? "?"} (peak {writer.peak_depth ?? 0})
                </dd>
                <dt>Running</dt>
                <dd>{writer.active_label ? `${writer.active_label}, ${formatMs(writer.active_age_ms)}` : "idle"}</dd>
                <dt>Queue wait</dt>
                <dd>
                  {formatMs(writer.queue_wait.p50_ms)} / {formatMs(writer.queue_wait.p95_ms)} / {formatMs(writer.queue_wait.p99_ms)}
                </dd>
                <dt>Exec</dt>
                <dd>
                  {formatMs(writer.exec.p50_ms)} / {formatMs(writer.exec.p95_ms)} / {formatMs(writer.exec.p99_ms)}
                </dd>
                <dt>Refused, expired</dt>
                <dd className={clsx((writer.rejected_busy ?? 0) + (writer.expired_before_execution ?? 0) > 0 && "speed-bad")}>
                  {writer.rejected_busy ?? 0}, {writer.expired_before_execution ?? 0} since start
                </dd>
              </dl>
              {writer.slowest_labels.length > 0 && (
                <table className="speed-table">
                  <thead>
                    <tr>
                      <th>Slowest writes (recent)</th>
                      <th className="speed-num">exec p99</th>
                      <th className="speed-num">wait p99</th>
                    </tr>
                  </thead>
                  <tbody>
                    {writer.slowest_labels.map((label) => (
                      <tr key={label.label}>
                        <td className="speed-route">{label.label}</td>
                        <td className="speed-num">{formatMs(label.exec_p99_ms)}</td>
                        <td className="speed-num">{formatMs(label.queue_wait_p99_ms)}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              )}
            </>
          )}
          <p className="speed-muted speed-canary">
            Canary: {report.canary.ok ? "healthy" : "failing"}
            {report.canary.sse_p95_ms !== null && report.canary.sse_p95_ms !== undefined && `, SSE p95 ${formatMs(report.canary.sse_p95_ms)}`}
          </p>
        </section>
      </div>
    </>
  );
}

export default function SpeedPage() {
  const [speedWindow, setSpeedWindow] = useState<SpeedWindow>("1h");
  const visible = useDocumentVisible();
  const { data, isLoading, isError, error, dataUpdatedAt } = useQuery({
    queryKey: ["speed", speedWindow],
    queryFn: () => fetchSpeed(speedWindow),
    refetchInterval: visible ? SPEED_REFRESH_MS : false,
  });

  let body;
  if (data) {
    body = <SpeedReport report={data} />;
  } else if (isLoading) {
    body = (
      <div className="speed-loading">
        <Spinner size="md" label="Loading speed report" />
      </div>
    );
  } else if (isError) {
    body = <EmptyState variant="error" title="The speed report is unavailable" description={error instanceof Error ? error.message : undefined} />;
  }

  return (
    <PageShell size="wide" className="speed-page">
      <header className="speed-header">
        <div>
          <h1 className="speed-title">Speed</h1>
          <p className="speed-summary">
            Latency measured on this runtime, kept in minute rollups.
            {data && ` Updated ${new Date(dataUpdatedAt).toLocaleTimeString()}.`}
          </p>
        </div>
        <div className="speed-segmented" role="group" aria-label="Window">
          {SPEED_WINDOWS.map((option) => (
            <button key={option} type="button" className={clsx("speed-segment", speedWindow === option && "speed-segment--on")} aria-pressed={speedWindow === option} onClick={() => setSpeedWindow(option)}>
              {option}
            </button>
          ))}
        </div>
      </header>
      {body}
    </PageShell>
  );
}

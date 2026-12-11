import { useState } from "react";
import { Link } from "react-router";
import { useQuery } from "@tanstack/react-query";
import clsx from "clsx";
import { EmptyState, PageShell, Spinner } from "@/shared/ui";
import { useDocumentVisible } from "@/shared/hooks/useDocumentVisible";
import { fetchSpeed, SPEED_WINDOWS, type SpeedResponse, type SpeedRouteGroup, type SpeedWindow } from "@/shared/api/speed";
import {
  catalogRpcRows,
  exemplarRows,
  formatCount,
  formatMs,
  formatPercentile,
  formatRate,
  formatSeconds,
  formatSpan,
  formatVital,
  sloTiles,
  sortRoutes,
  waterfallBars,
  waterfallScale,
  type RouteSort,
  type WaterfallBar,
} from "./speedModel";
import "./SpeedPage.css";
import { SettingsTabs } from "@/app/navigation/SettingsTabs";

// The report is per-minute rollups from speed.db, so nothing on it changes
// faster than once a minute; a 30 s refetch while the tab is visible keeps it
// current without a stream. Paused while hidden.
const SPEED_REFRESH_MS = 30_000;

const ROUTE_SORTS: ReadonlyArray<[RouteSort, string]> = [
  ["volume", "By volume"],
  ["p95", "By p95"],
  ["time", "By time"],
];

function PathBars({ id, title, note, bars }: { id: string; title: string; note: string; bars: WaterfallBar[] }) {
  return (
    <section className="speed-section" aria-labelledby={`speed-${id}`}>
      <h2 id={`speed-${id}`} className="speed-section-title">
        {title}
      </h2>
      <p className="speed-section-note">{note}</p>
      <ol className="speed-waterfall" data-testid={`speed-${id}`}>
        {bars.map((bar) => (
          <li key={bar.hop} className="speed-hop">
            <span className="speed-hop-title" title={bar.source}>
              {bar.title}
              {bar.diagnostic && <span className="speed-tag">diagnostic</span>}
              {bar.note && <span className="speed-hop-note">{bar.note}</span>}
            </span>
            <span className="speed-hop-track" aria-hidden="true">
              <span className="speed-hop-p95" style={{ width: `${bar.p95Pct}%` }} />
              <span className="speed-hop-p50" style={{ width: `${bar.p50Pct}%` }} />
            </span>
            <span className="speed-hop-values">
              <span>{bar.hasData ? `${bar.p50} / ${bar.p95}` : bar.samples && bar.samples !== "n 0" ? bar.samples : "no data"}</span>
              {bar.hasData && bar.samples && <span className="speed-hop-samples">{bar.samples}</span>}
            </span>
          </li>
        ))}
      </ol>
    </section>
  );
}

function RouteTable({ group, sort }: { group: SpeedRouteGroup; sort: RouteSort }) {
  const routes = sortRoutes(group.routes, sort);
  return (
    <section className="speed-section" aria-labelledby={`speed-routes-${group.id}`}>
      <h3 id={`speed-routes-${group.id}`} className="speed-subtitle">
        {group.title}
        <span className="speed-muted">
          {" "}
          · {formatRate(group.rate_per_min)} per min · {formatSeconds(group.total_s)} server time
        </span>
      </h3>
      <p className="speed-section-note">{group.description}</p>
      {routes.length === 0 ? (
        <p className="speed-muted">No requests in this window.</p>
      ) : (
        <table className="speed-table" data-testid={`speed-routes-${group.id}`}>
          <thead>
            <tr>
              <th>Route</th>
              <th className="speed-num">per min</th>
              <th className="speed-num speed-col-optional">errors</th>
              <th className="speed-num speed-col-optional">p50</th>
              <th className="speed-num">p95</th>
              <th className="speed-num speed-col-optional">p99</th>
              <th className="speed-num">time</th>
            </tr>
          </thead>
          <tbody>
            {routes.map((route) => (
              <tr key={`${route.method} ${route.route}`}>
                <td className="speed-route">
                  <span className="speed-method">{route.method}</span> {route.route}
                </td>
                <td className="speed-num">{formatRate(route.rate_per_min)}</td>
                <td className={clsx("speed-num speed-col-optional", route.error_pct > 0 && "speed-bad")}>
                  {route.error_pct > 0 ? `${route.error_pct.toFixed(1)}%` : "0"}
                </td>
                <td className="speed-num speed-col-optional">{formatPercentile(route.p50_ms, route.n)}</td>
                <td className="speed-num">{formatPercentile(route.p95_ms, route.n)}</td>
                <td className="speed-num speed-col-optional">{formatPercentile(route.p99_ms, route.n)}</td>
                <td className="speed-num">{formatSeconds(route.total_s)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </section>
  );
}

export function SpeedReport({ report }: { report: SpeedResponse }) {
  const [routeSort, setRouteSort] = useState<RouteSort>("volume");
  const tiles = sloTiles(report.slos);
  const scale = waterfallScale([...report.write_path, ...report.read_path]);
  const writeBars = waterfallBars(report.write_path, scale);
  const readBars = waterfallBars(report.read_path, scale);
  const transcriptPath = report.transcript_path ?? [];
  const transcriptBars = waterfallBars(transcriptPath, waterfallScale(transcriptPath));
  const rpcs = report.catalog_rpcs;
  const rpcRows = catalogRpcRows(rpcs.methods);
  const loop = report.event_loop;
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

      <div className="speed-columns">
        <PathBars id="write-path" title="Write path, machine to catalog" note="Solid is p50, the lighter extension p95. One scale for both paths; hops do not add up." bars={writeBars} />
        <PathBars id="read-path" title="Read path, catalog to paint" note="The timeline read runs inside each push; paint is measured in the browser." bars={readBars} />
      </div>

      {transcriptBars.length > 0 && (
        <PathBars
          id="transcript-path"
          title="Transcript row, provider to paint"
          note="One live row per hop, each on one clock; upload and SSE to browser are half a measured round trip. Machine and server hops cover every live envelope, the rest only rows a browser painted."
          bars={transcriptBars}
        />
      )}

      <section className="speed-section" aria-labelledby="speed-catalog">
        <h2 id="speed-catalog" className="speed-section-title">Catalog load</h2>
        <p className="speed-section-note" data-testid="speed-catalog-summary">
          The server waited {rpcs.seconds_per_min.toFixed(1)} s per minute on catalogd ({formatCount(rpcs.n)} calls). Every method below
          shares catalogd with the timeline read.
        </p>
        {rpcRows.length === 0 ? (
          <p className="speed-muted">No catalog calls in this window.</p>
        ) : (
          <table className="speed-table" data-testid="speed-catalog-rpcs">
            <thead>
              <tr>
                <th>Method</th>
                <th className="speed-num">per min</th>
                <th className="speed-num speed-col-optional">p50</th>
                <th className="speed-num">p95</th>
                <th className="speed-share-head">share of wait</th>
                <th className="speed-num">time</th>
              </tr>
            </thead>
            <tbody>
              {rpcRows.map((row) => (
                <tr key={row.method} className={clsx(row.readPath && "speed-row-read-path")}>
                  <td className="speed-route">
                    {row.method}
                    {row.readPath && <span className="speed-tag">timeline read</span>}
                  </td>
                  <td className="speed-num">{row.rate}</td>
                  <td className="speed-num speed-col-optional">{row.p50}</td>
                  <td className="speed-num">{row.p95}</td>
                  <td>
                    <span className="speed-share">
                      <span className="speed-share-track" aria-hidden="true">
                        <span className="speed-share-fill" style={{ width: `${Math.min(100, row.sharePct)}%` }} />
                      </span>
                      <span className="speed-num">{row.sharePct.toFixed(0)}%</span>
                    </span>
                  </td>
                  <td className="speed-num">{row.time}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
        <p className="speed-loop" data-testid="speed-event-loop">
          <span className="speed-loop-label">Server event loop</span>{" "}
          {loop.n === 0
            ? "not measured in this window"
            : `late by ${formatPercentile(loop.p50_ms, loop.n)} p50, ${formatPercentile(loop.p99_ms, loop.n)} p99; ${formatCount(loop.stalls)} stall${loop.stalls === 1 ? "" : "s"} over ${loop.stall_ms} ms`}
        </p>
      </section>

      <section className="speed-section" aria-labelledby="speed-routes">
        <div className="speed-section-head">
          <h2 id="speed-routes" className="speed-section-title">Routes</h2>
          <div className="speed-segmented" role="group" aria-label="Sort routes">
            {ROUTE_SORTS.map(([sort, label]) => (
              <button key={sort} type="button" className={clsx("speed-segment", routeSort === sort && "speed-segment--on")} aria-pressed={routeSort === sort} onClick={() => setRouteSort(sort)}>
                {label}
              </button>
            ))}
          </div>
        </div>
        {report.route_groups.map((group) => (
          <RouteTable key={group.id} group={group} sort={routeSort} />
        ))}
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
                    <td className="speed-route">{row.what}</td>
                    <td>{row.href ? <Link to={row.href}>{row.refLabel}</Link> : <span className="speed-muted">{row.refLabel}</span>}</td>
                    <td className="speed-muted speed-nowrap">{row.at.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}</td>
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
                  <td className="speed-num">{formatVital(vital.p50, vital.unit, vital.n)}</td>
                  <td className="speed-num">{formatVital(vital.p75, vital.unit, vital.n)}</td>
                  <td className="speed-num">{formatVital(vital.p95, vital.unit, vital.n)}</td>
                  <td className="speed-num">{formatCount(vital.n)}</td>
                </tr>
              ))}
            </tbody>
          </table>

          <h2 className="speed-section-title speed-section-title--spaced">Catalog writer</h2>
          {!writer.available ? (
            <p className="speed-muted">catalogd did not answer for its writer stats.</p>
          ) : (
            <dl className="speed-facts" data-testid="speed-writer">
              <dt>Queue now</dt>
              <dd>
                {writer.depth ?? 0} of {writer.max_depth ?? "?"} (peak {writer.peak_depth ?? 0})
              </dd>
              <dt>Running</dt>
              <dd>{writer.active_label ? `${writer.active_label}, ${formatMs(writer.active_age_ms)}` : "idle"}</dd>
              <dt>Refused, expired</dt>
              <dd className={clsx((writer.rejected_busy ?? 0) + (writer.expired_before_execution ?? 0) > 0 && "speed-bad")}>
                {writer.rejected_busy ?? 0}, {writer.expired_before_execution ?? 0} since start
              </dd>
            </dl>
          )}
          {writer.labels.length > 0 && (
            <table className="speed-table" data-testid="speed-writer-labels">
              <thead>
                <tr>
                  <th>Writes, by time holding the writer</th>
                  <th className="speed-num">p50</th>
                  <th className="speed-num">p99</th>
                  <th className="speed-num">time</th>
                </tr>
              </thead>
              <tbody>
                {writer.labels.map((label) => (
                  <tr key={label.label}>
                    <td className="speed-route">{label.label}</td>
                    <td className="speed-num">{formatPercentile(label.p50_ms, label.n)}</td>
                    <td className="speed-num">{formatPercentile(label.p99_ms, label.n)}</td>
                    <td className="speed-num">{formatSeconds(label.total_s)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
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
    <PageShell size="narrow" className="speed-page">
      <SettingsTabs />
      <header className="speed-header">
        <div>
          <h1 className="speed-title">Speed</h1>
          <p className="speed-summary">
            How fast this Longhouse responds, measured on this server in one-minute rollups.
            {data?.ledger.available && ` ${data.window} window, ${formatSpan(data.ledger.window_minutes ?? 0)} of it measured; rates are per measured minute.`}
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

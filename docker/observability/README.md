# Longhouse observability stack (god view)

Opt-in Prometheus + Grafana that scrapes the runtime's `/metrics` and renders a
unified dashboard across the instance and every device.

The runtime already emits the metrics; this stack just collects and retains
them. It is opt-in and separate from `make dev`, which stays lean.

## What it shows

- **Live ship path** — `event_age_at_ingest` p50/p95 (engine→server hop) and
  ingest throughput by provider.
- **Server write pressure** — catalogd single-writer queue wait and exec p95
  (from its `writer.stats.v2` RPC), queue depth, busy refusals, and Live Store
  WAL bytes. The same histograms feed the `/speed` page through `speed.db`.
- **Per-device shipping** — ship latency, spool pending/dead, archive backlog,
  heartbeat age, offline count, consecutive failures (previously latest-only in
  the `agent_heartbeats` table).

## Run it

1. The runtime gates `/metrics`. Set a token on the runtime:

   ```bash
   export LONGHOUSE_METRICS_TOKEN=$(openssl rand -hex 16)
   longhouse-server serve   # or export it before `make dev-demo`
   ```

2. Bring up the stack with the same token so Prometheus can authenticate:

   ```bash
   LONGHOUSE_METRICS_TOKEN=$LONGHOUSE_METRICS_TOKEN make observability-up
   open http://localhost:3001   # Grafana — admin / ${GRAFANA_ADMIN_PASSWORD:-admin}
   ```

   The "Longhouse God View" dashboard is provisioned automatically.

`make observability-down` stops it.

## Targeting a different runtime

`RUNTIME_METRICS_TARGET` defaults to `host.docker.internal:8080` (a local
`longhouse-server serve`). Override for the `make dev-demo` backend or a remote host:

```bash
RUNTIME_METRICS_TARGET=host.docker.internal:47300 make observability-up
```

## Traces

Neither the server nor the engine exports traces. The server's signal is the
Prometheus `/metrics` endpoint above; the engine's telemetry path is the
heartbeat it already sends to the server. No Tempo backend is included.

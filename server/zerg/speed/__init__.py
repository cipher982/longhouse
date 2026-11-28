"""Speed ledger: latency histograms measured once, kept in ``speed.db``, shown on /speed.

``prometheus_client`` (``zerg.metrics``) stays the only write API. A background
scraper (``ledger``) copies per-minute bucket deltas into a sidecar SQLite file;
``query`` merges them back into percentiles for ``GET /api/speed`` and the
selfcheck verdict; ``slos`` loads ``config/speed-slos.toml``.
"""

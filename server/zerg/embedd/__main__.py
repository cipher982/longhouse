"""CLI entry point: ``python -m zerg.embedd``."""

from __future__ import annotations

import argparse
import logging
import os

from zerg.embedd.server import run_embedd


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Shared stateless ONNX embedding daemon (longhouse-embedd)")
    parser.add_argument("--host", default=os.getenv("LONGHOUSE_EMBEDD_HOST", "127.0.0.1"))
    parser.add_argument("--port", type=int, default=int(os.getenv("LONGHOUSE_EMBEDD_PORT", "8090")))
    parser.add_argument(
        "--socket",
        default=os.getenv("LONGHOUSE_EMBEDD_SOCKET", ""),
        help="Unix domain socket path (overrides --host/--port when set)",
    )
    parser.add_argument(
        "--socket-mode",
        default=os.getenv("LONGHOUSE_EMBEDD_SOCKET_MODE", "0666"),
        help="Octal permissions for Unix domain socket (default: 0666)",
    )
    parser.add_argument(
        "--model-dir",
        default=os.getenv("LONGHOUSE_EMBED_MODEL_DIR", ""),
        help="Optional pre-provisioned ONNX model directory",
    )
    args = parser.parse_args(argv)

    logging.basicConfig(
        level=os.getenv("LOG_LEVEL", "INFO").upper(),
        format="%(asctime)s %(levelname)s %(name)s: %(message)s",
    )
    run_embedd(
        host=args.host,
        port=args.port,
        socket_path=args.socket.strip() or None,
        socket_mode=int(args.socket_mode, 8),
        model_dir=args.model_dir.strip() or None,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

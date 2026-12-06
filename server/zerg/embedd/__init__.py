"""Shared host-local ONNX embedding daemon (``longhouse-embedd``).

Serves one process-wide ``LocalEmbedder`` over HTTP (TCP or Unix domain socket)
so multiple tenant containers on a host share one copy of the FP16 ONNX weights
instead of pinning ~1 GiB of duplicate model memory per tenant.
"""

from zerg.embedd.server import create_embedd_app
from zerg.embedd.server import run_embedd

__all__ = ["create_embedd_app", "run_embedd"]

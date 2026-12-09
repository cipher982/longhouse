"""Patch a catalog store module-level name everywhere CatalogStore and handlers read it.

CatalogStore's methods live in ``zerg.catalogd.store_mixins.*``, and daemon RPC
handlers live in ``zerg.catalogd.handlers.*``. Both bind store helpers and
constants at import time, so patching only ``zerg.catalogd.store`` would miss
references that moved. This patches the name in ``store`` and in every mixin or
handler module bound to the same object.
"""

from __future__ import annotations

import importlib
import pkgutil
from typing import Any

import pytest

import zerg.catalogd.handlers as handlers
import zerg.catalogd.state_writer as state_writer
import zerg.catalogd.store as store
import zerg.catalogd.store_mixins as store_mixins


def patch_store_global(monkeypatch: pytest.MonkeyPatch, name: str, value: Any) -> None:
    original = getattr(store, name)
    modules = (
        [store, handlers, state_writer]
        + [importlib.import_module(f"{store_mixins.__name__}.{info.name}") for info in pkgutil.iter_modules(store_mixins.__path__)]
        + [importlib.import_module(f"{handlers.__name__}.{info.name}") for info in pkgutil.iter_modules(handlers.__path__)]
    )
    for module in modules:
        if getattr(module, name, None) is original:
            monkeypatch.setattr(module, name, value)

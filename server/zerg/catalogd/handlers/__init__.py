"""CatalogDaemon RPC handler mixins, route table, and payload validators."""

from zerg.catalogd.handlers.accounts_machines import AccountsMachinesHandlersMixin
from zerg.catalogd.handlers.control_console import ControlConsoleHandlersMixin
from zerg.catalogd.handlers.inputs_render import InputsRenderHandlersMixin
from zerg.catalogd.handlers.routes import CATALOGD_INLINE_METHODS
from zerg.catalogd.handlers.routes import CATALOGD_ROUTES
from zerg.catalogd.handlers.routes import _Route
from zerg.catalogd.handlers.sessions import SessionsHandlersMixin
from zerg.catalogd.handlers.storage_projectors import StorageProjectorsHandlersMixin

__all__ = [
    "AccountsMachinesHandlersMixin",
    "CATALOGD_INLINE_METHODS",
    "CATALOGD_ROUTES",
    "ControlConsoleHandlersMixin",
    "InputsRenderHandlersMixin",
    "SessionsHandlersMixin",
    "StorageProjectorsHandlersMixin",
    "_Route",
]

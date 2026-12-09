"""CatalogStore, split by responsibility.

Each module holds one mixin of CatalogStore's methods; `zerg.catalogd.store`
composes them and remains the public import path. Mixins import shared helpers
directly from leaf helper modules (`_common`, `_console_turns`,
`_provider_facts`, `_runtime_delegation`, `_session_facts`, `_storage_render`,
`_timeline_visibility`, `state_writer`) rather than back-importing
`zerg.catalogd.store`.
"""

"""A catalog schema version bump cannot ship through Release; fail here, not at deploy."""

from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION

# The version every hosted catalog runs today. The release labels an image with
# reader bounds equal to CATALOG_SCHEMA_VERSION (scripts/ops/runtime-schema.py)
# and the control plane refuses a deploy whose bounds exclude the predecessor's
# schema ("predecessor schema is outside target reader bounds"). A bump passed
# every test and stopped the canary twice (2b547ab88, 21d19a0db fixed them).
DEPLOYED_CATALOG_SCHEMA_VERSION = 5


def test_catalog_schema_version_is_the_deployed_one():
    assert CATALOG_SCHEMA_VERSION == DEPLOYED_CATALOG_SCHEMA_VERSION, (
        "CATALOG_SCHEMA_VERSION changed. Release cannot deploy a schema version bump: the control plane "
        "refuses an image whose reader bounds exclude the running tenant's schema, so canary and dogfood stop. "
        "Make the catalog change at startup instead (idempotent DDL, or a one-shot pass gated on a catalog_meta "
        "marker such as render_state_generation; see commits 2b547ab88 and 21d19a0db). Changing this pin is only "
        "right together with a deploy path that submits a schema_affecting deployment."
    )


def test_release_schema_labels_resolve_from_this_tree():
    """Release labels the image with scripts/ops/runtime-schema.py, which only Release runs.

    It parses schema.py and the reader bounds in catalogd/server.py by shape; a
    refactor of either (say `schema.CATALOG_SCHEMA_VERSION`, or widened bounds)
    stops the image build in Release. Resolve it here so that fails first.
    """
    import importlib.util
    from pathlib import Path

    root = Path(__file__).resolve().parents[2]
    spec = importlib.util.spec_from_file_location("runtime_schema", root / "scripts" / "ops" / "runtime-schema.py")
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)

    labels = module.resolve_schema(root)
    assert (labels["schema_version"], labels["schema_min_reader"], labels["schema_max_reader"]) == (
        CATALOG_SCHEMA_VERSION,
        CATALOG_SCHEMA_VERSION,
        CATALOG_SCHEMA_VERSION,
    )

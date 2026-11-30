"""These modules carry the coordination contract inline instead of reading
``config/coordination_contract.json`` at import. The reason was the provider factory (retired
2026-11-21): its verifier imported them from a pinned bundle that could never gain a file, and
reading the JSON broke every factory image build (Factory Image run 38020297427). No current
consumer needs the inline copy; these tests keep it in step with the schema while it exists."""

from __future__ import annotations

from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PINNED_READERS = (ROOT / "server" / "zerg" / "provider_contract" / "hook_scripts.py",)


def test_pinned_contract_readers_read_no_file_at_import() -> None:
    for path in PINNED_READERS:
        text = path.read_text(encoding="utf-8")
        assert "coordination_contract.json" not in text, path
        assert "# BEGIN GENERATED COORDINATION CONTRACT" in text, path


def test_the_inline_copies_match_the_schema() -> None:
    import importlib.util

    from zerg.services.shipper import hooks

    spec = importlib.util.spec_from_file_location(
        "generate_coordination_contract", ROOT / "scripts" / "generate" / "generate_coordination_contract.py"
    )
    generator = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(generator)
    contract = generator.load_contract()
    assert hooks.COORDINATION_BOOTSTRAP == contract["session_start"]

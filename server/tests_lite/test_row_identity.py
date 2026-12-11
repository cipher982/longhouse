"""A served row's id and cursor survive a repair (transcript-revision-sync.md, "Row identity").

A semantic repair re-seals render objects with corrected interaction kinds.
It must not move a row: clients merge pages by id and read on from cursors.
"""

from uuid import UUID
from uuid import uuid4

import pytest

import zerg.services.storage_v2_semantics as semantics
from zerg.routers.agents_storage_v2 import _render_event_wire
from zerg.storage_v2.render_objects import RenderObjectSpec
from zerg.storage_v2.render_objects import RenderRecord


def _spec(provider: str) -> RenderObjectSpec:
    records = (
        RenderRecord(
            event_id="u-1", order_time_us=1_790_000_000_000_000, source_position=0, event_subordinal=0, role="user", content_text="go"
        ),
        RenderRecord(
            event_id="u-1-text-0",
            order_time_us=1_790_000_000_100_000,
            source_position=120,
            event_subordinal=0,
            role="assistant",
            content_text="on it",
        ),
        RenderRecord(
            event_id="n-2",
            order_time_us=1_790_000_000_200_000,
            source_position=240,
            event_subordinal=0,
            role="user",
            content_text="<task-notification>done</task-notification>",
        ),
    )
    return RenderObjectSpec(
        session_id=uuid4(),
        render_generation=uuid4(),
        parser_revision="engine-parser-v13",
        ordering_revision="semantic-order-v2",
        machine_id="cinder",
        provider=provider,
        opaque_source_id="path-sha256:abc",
        source_epoch=uuid4(),
        source_envelope_id="e" * 64,
        records=records,
    )


class _Decoded:
    def __init__(self, spec: RenderObjectSpec) -> None:
        self.spec = spec


@pytest.mark.asyncio
@pytest.mark.parametrize("provider", ["claude", "codex", "antigravity", "omp", "pi", "opencode", "cursor"])
async def test_a_semantic_repair_keeps_every_row_id_and_cursor(monkeypatch, provider):
    spec = _spec(provider)

    async def recovered(**_kwargs):
        # The repair reclassifies two rows, as a Claude settle pass does.
        return {0: "user_prompt", 2: "provider_notification"}

    monkeypatch.setattr(semantics, "recover_render_interaction_kinds", recovered)
    repaired = await semantics.recover_render_spec(
        catalog=None,  # type: ignore[arg-type]
        raw_workers=None,
        session_id=str(spec.session_id),
        owner_id="1",
        spec=spec,
        manifest_cache={},
    )

    assert [record.interaction_kind for record in repaired.records] == ["user_prompt", None, "provider_notification"]
    generation = UUID(int=7)
    before = [_render_event_wire(spec.session_id, generation, _Decoded(spec), record) for record in spec.records]
    after = [_render_event_wire(spec.session_id, generation, _Decoded(repaired), record) for record in repaired.records]
    assert [event["event_id"] for event in after] == [event["event_id"] for event in before]
    assert [event["cursor"] for event in after] == [event["cursor"] for event in before]

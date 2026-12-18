"""Provider-native local controls must not read as prompts.

A Claude session that began with `/effort high` was once titled "Effort level settings", because the provider persists
its local commands as `role=user` rows. The same mistake corrupts counts, previews, search, embeddings, exports and turn
boundaries, so all of them read one deterministic classification, and only exact native evidence may exclude a record.
"""

from __future__ import annotations

import json
from pathlib import Path

from zerg.provider_contract.provider_interaction_semantics import INTERACTION_DURABLE_USER_MESSAGE
from zerg.provider_contract.provider_interaction_semantics import INTERACTION_LOCAL_CONTROL
from zerg.provider_contract.provider_interaction_semantics import INTERACTION_LOCAL_CONTROL_OUTPUT
from zerg.provider_contract.provider_interaction_semantics import INTERACTION_UNKNOWN_USER_INPUT
from zerg.provider_contract.provider_interaction_semantics import classify_provider_interaction

FIXTURES = Path(__file__).parent / "fixtures" / "provider_interactions"


def _classify_claude_rows(name: str) -> list[dict]:
    context: dict = {}
    facts = []
    for line in (FIXTURES / name).read_text().splitlines():
        raw = json.loads(line)
        facts.append(
            classify_provider_interaction(
                "claude",
                role="user",
                content_text=raw["message"]["content"],
                raw_json=raw,
                sequence_context=context,
            )
        )
    return facts


def test_claude_effort_command_rows_are_local_controls_and_only_the_real_prompt_is_title_eligible() -> None:
    facts = _classify_claude_rows("claude-2.1.219-effort.jsonl")

    assert [f["interaction_kind"] for f in facts] == [
        INTERACTION_LOCAL_CONTROL,
        INTERACTION_LOCAL_CONTROL,
        INTERACTION_LOCAL_CONTROL_OUTPUT,
        INTERACTION_DURABLE_USER_MESSAGE,
    ]
    assert [f["title_eligible"] for f in facts] == [False, False, False, True]


def test_claude_command_rows_without_prompt_id_fall_back_to_the_uuid_chain() -> None:
    # Many real transcripts omit promptId; the native uuid/parentUuid chain ties the envelope to its caveat instead.
    facts = _classify_claude_rows("claude-2.1.92-effort-no-prompt-id.jsonl")

    assert facts[-1]["title_eligible"] is True
    assert not any(f["title_eligible"] for f in facts[:-1])


def test_unknown_slash_input_stays_an_eligible_user_message() -> None:
    # Some providers send custom slash commands to the model, and a user may type one on purpose: a leading "/" is
    # never enough evidence to exclude a record.
    fact = classify_provider_interaction("claude", role="user", content_text="/my-custom-command do the thing")

    assert fact["title_eligible"] is True
    assert fact["interaction_kind"] in {INTERACTION_DURABLE_USER_MESSAGE, INTERACTION_UNKNOWN_USER_INPUT}


def test_a_prompt_that_only_quotes_the_command_tags_stays_eligible() -> None:
    # Without the caveat/promptId sequence evidence, tag text is just text.
    quoted = "<command-name>/effort</command-name>\n<command-message>effort</command-message>\n<command-args>high</command-args>"
    raw = {"type": "user", "promptId": "p-quoted", "message": {"role": "user", "content": quoted}}

    fact = classify_provider_interaction("claude", role="user", content_text=quoted, raw_json=raw, sequence_context={})

    assert fact["title_eligible"] is True

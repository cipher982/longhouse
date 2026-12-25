"""A wait that expires says what it was waiting on.

For each producer family the same pair of fakes: one in which the provider's
turn stalls, one in which the provider answers and Longhouse never serves the
answer. The two must declare different kinds, read from what the provider
itself recorded, never from the wording of the timeout.
"""

from __future__ import annotations

import re
from pathlib import Path

import pytest

from zerg.qa import cursor_helm_product_e2e
from zerg.qa import wait_kind
from zerg.qa.live_kit import poll as wait_kind_poll
from zerg.qa.wait_kind import LONGHOUSE_ENGINE
from zerg.qa.wait_kind import LONGHOUSE_INGEST
from zerg.qa.wait_kind import PROVIDER_PROCESS
from zerg.qa.wait_kind import PROVIDER_TURN
from zerg.qa.wait_kind import RUNTIME_HOST
from zerg.qa.wait_kind import expired
from zerg.qa.wait_kind import expired_wait
from zerg.qa.wait_kind import failure_fields
from zerg.qa.wait_kind import waited_on

MARKER = "LH_FIXTURE_REPLY_abc"


# --- the declaration itself ---------------------------------------------------


def test_an_expired_wait_keeps_its_type_and_message_and_carries_its_kind() -> None:
    error = expired(TimeoutError("timed out waiting for the reply"), PROVIDER_TURN)

    assert type(error) is TimeoutError
    assert str(error) == "timed out waiting for the reply"
    assert waited_on(error) == PROVIDER_TURN
    assert failure_fields(error) == {"waited_on": "provider_turn"}
    assert wait_kind.FIELD == "waited_on"
    assert set(wait_kind.WAIT_KINDS) == {PROVIDER_TURN, PROVIDER_PROCESS, LONGHOUSE_ENGINE, LONGHOUSE_INGEST, RUNTIME_HOST}


def test_a_kind_outside_the_vocabulary_cannot_be_declared() -> None:
    with pytest.raises(ValueError, match="unknown wait kind"):
        expired(RuntimeError("x"), "somewhere_else")
    # A stray attribute is not a declaration either.
    stray = RuntimeError("x")
    stray.waited_on = "somewhere_else"  # type: ignore[attr-defined]
    assert waited_on(stray) is None
    assert failure_fields(RuntimeError("not a wait")) == {}
    assert failure_fields(None) == {}


def test_one_writer_puts_a_declaration_in_an_artifact_and_refuses_anything_else() -> None:
    assert wait_kind.declared(None) == {}
    assert wait_kind.declared(PROVIDER_TURN) == {"waited_on": "provider_turn"}
    for stray in ("", "somewhere_else", "Provider_Turn", 1, True, ["provider_turn"], {"waited_on": "provider_turn"}):
        with pytest.raises(ValueError, match="unknown wait kind"):
            wait_kind.declared(stray)


def test_no_producer_writes_the_field_except_through_that_writer() -> None:
    """A kind read from another artifact, or built by hand, is validated where it is handed on."""

    qa = Path(wait_kind.__file__).parent
    hand_written = re.compile(
        r"""["']waited_on["']\s*:|\{\s*(?:WAITED_ON_)?FIELD\s*:|\[(?:WAITED_ON_)?FIELD\]\s*=|\[["']waited_on["']\]\s*="""
    )
    offenders = {
        path.name: [line.strip() for line in path.read_text(encoding="utf-8").splitlines() if hand_written.search(line)]
        for path in sorted(qa.rglob("*.py"))
        if path.name != "wait_kind.py"
    }
    assert {name: lines for name, lines in offenders.items() if lines} == {}


def test_the_kind_follows_an_explicit_cause_and_never_an_incidental_context() -> None:
    stall = expired(RuntimeError("timed out waiting for the reply"), PROVIDER_TURN)

    # A producer that adds diagnostics re-raises from the wait: still that wait.
    try:
        try:
            raise stall
        except RuntimeError as exc:
            raise RuntimeError(f"{exc}; diagnostic={{}}") from exc
    except RuntimeError as wrapped:
        assert waited_on(wrapped) == PROVIDER_TURN

    # An error raised while the wait was being handled is a different failure.
    try:
        try:
            raise stall
        except RuntimeError:
            raise RuntimeError("cleanup could not remove the workspace")  # noqa: B904 - the point of the test
    except RuntimeError as unrelated:
        assert unrelated.__context__ is stall
        assert waited_on(unrelated) is None


# --- OpenCode: the provider's own message store -------------------------------


# --- Claude: its own transcript ------------------------------------------------


# --- Cursor: its own hooks ------------------------------------------------------


def test_a_cursor_turn_wait_is_on_the_model_only_once_cursor_took_the_prompt() -> None:
    step = "LONGHOUSE_CURSOR_STEP_abc"
    taken = {"event": "beforeSubmitPrompt", "prompt": f"Run `sleep 6; echo {step}_1` then two more", "generation_id": "g1"}
    stopped = {"event": "stop", "status": "error", "generation_id": "g1"}
    other = {"event": "beforeSubmitPrompt", "prompt": "an earlier prompt", "generation_id": "g0"}

    assert cursor_helm_product_e2e.open_turn_waited_on([other, taken], step) == PROVIDER_TURN
    # Longhouse sent the prompt and Cursor's hooks never show it taken.
    assert cursor_helm_product_e2e.open_turn_waited_on([other], step) is None
    # Cursor ended the turn itself before the step ran.
    assert cursor_helm_product_e2e.open_turn_waited_on([taken, stopped], step) is None


# --- Codex: the bridge's turn state beside Codex's own rollout -------------------


# --- Console: the adapter's claim, then the served reply --------------------------


def test_a_wait_that_cannot_determine_its_kind_declares_nothing_and_keeps_its_timeout() -> None:
    def unreadable() -> str:
        raise OSError("the provider's record could not be read")

    timeout = RuntimeError("timed out waiting for the reply")
    # The timeout is what is raised, undeclared; the reader's own error does not replace it.
    assert expired_wait(timeout, unreadable) is timeout and waited_on(timeout) is None
    assert waited_on(expired_wait(RuntimeError("timed out"), lambda: PROVIDER_TURN)) == PROVIDER_TURN
    assert waited_on(expired_wait(RuntimeError("timed out"), LONGHOUSE_INGEST)) == LONGHOUSE_INGEST
    assert waited_on(expired_wait(RuntimeError("timed out"), lambda: None)) is None
    # Through a producer's own wait helper.
    with pytest.raises(RuntimeError, match="^timed out waiting for the hosted reply$") as raised:
        cursor_helm_product_e2e._wait_until(lambda: None, timeout=0.01, description="the hosted reply", waited_on=unreadable)
    assert waited_on(raised.value) is None


# --- direct native Resume: the hosted transcript against the provider's own record -


ECHO = f"Reply with exactly {MARKER}"


def _cursor_first_turn(reply: str) -> list[dict[str, object]]:
    """Cursor's hooks for a first turn, in the shape the factory retained on 2026-11-16."""

    return [
        {"event": "beforeSubmitPrompt", "prompt": ECHO, "generation_id": "g1"},
        {"event": "afterAgentThought", "text": f'The user wants me to reply with exactly "{MARKER}".', "generation_id": "g1"},
        {"event": "afterAgentResponse", "text": reply, "generation_id": "g1"},
        {"event": "stop", "status": "completed", "generation_id": "g1"},
    ]


def test_a_cursor_reply_that_repeats_the_prompt_is_a_decline_not_a_slow_archive() -> None:
    """Factory cell cursor_helm_steer_active failed three times with Cursor answering its own prompt back.

    The archive served the repeat; the waiter only asked whether the marker had
    been answered, burned the timeout and declared Longhouse's ingest.
    """

    rows = _cursor_first_turn(ECHO)

    assert cursor_helm_product_e2e.reply_state(rows, [ECHO], MARKER) == "declined"
    # The archive has not served the repeat yet: still waiting on it.
    assert cursor_helm_product_e2e.reply_state(rows, [], MARKER) == "pending"
    # An archived answer wins over any earlier repeat.
    assert cursor_helm_product_e2e.reply_state(rows, [ECHO, MARKER], MARKER) == "answered"
    # A real answer that is not archived yet is the archive's to serve, never a decline.
    assert cursor_helm_product_e2e.reply_state(_cursor_first_turn(MARKER), [], MARKER) == "pending"


def test_a_cursor_repeat_is_attributed_by_whether_the_archive_served_it() -> None:
    rows = _cursor_first_turn(ECHO)

    assert cursor_helm_product_e2e.hosted_reply_waited_on(rows, MARKER, [ECHO]) == PROVIDER_TURN
    # Cursor said it, Longhouse did not serve it: that one is ingest.
    assert cursor_helm_product_e2e.hosted_reply_waited_on(rows, MARKER, []) == LONGHOUSE_INGEST
    # No view of the archive: nothing to declare about a reply that did not answer.
    assert cursor_helm_product_e2e.hosted_reply_waited_on(rows, MARKER) is None
    # A real answer the archive lacks is ingest, as before.
    assert cursor_helm_product_e2e.hosted_reply_waited_on(_cursor_first_turn(MARKER), MARKER, []) == LONGHOUSE_INGEST


def _fake_cursor(replies: list[str]):
    """A Cursor whose Nth turn answers ``replies[N]``, with the archive serving each as it lands."""

    rows: list[dict[str, object]] = []
    served: list[str] = []
    sends: list[str] = []

    def take_prompt(prompt: str) -> None:
        reply = replies[len(sends)]
        sends.append(prompt)
        rows.append({"event": "beforeSubmitPrompt", "prompt": prompt, "generation_id": f"g{len(sends)}"})
        rows.append({"event": "afterAgentResponse", "text": reply, "generation_id": f"g{len(sends)}"})
        served.append(reply)

    take_prompt(ECHO)
    return rows, served, sends, take_prompt


def test_a_repeated_prompt_is_asked_again_once_and_recorded(monkeypatch) -> None:
    rows, served, sends, take_prompt = _fake_cursor([ECHO, MARKER])
    monkeypatch.setattr(cursor_helm_product_e2e, "_wait_until", lambda read, **kw: wait_kind_poll(read, **kw))
    declines: list[str] = []

    reply = cursor_helm_product_e2e.wait_for_marker_reply(
        MARKER,
        "first Cursor reply in hosted archive",
        hosted_events=lambda: {"events": [{"role": "assistant", "content_text": text} for text in served]},
        hook_rows=lambda: list(rows),
        resend=lambda: take_prompt(f"again {MARKER}"),
        declines=declines,
        timeout=2,
    )

    assert declines == [ECHO]
    assert len(sends) == 2
    assert MARKER in [event["content_text"] for event in reply["events"]]


def test_a_prompt_repeated_twice_fails_as_the_provider_turn(monkeypatch) -> None:
    rows, served, sends, take_prompt = _fake_cursor([ECHO, ECHO])
    monkeypatch.setattr(cursor_helm_product_e2e, "_wait_until", lambda read, **kw: wait_kind_poll(read, **kw))
    declines: list[str] = []

    with pytest.raises(RuntimeError, match="repeated the prompt") as raised:
        cursor_helm_product_e2e.wait_for_marker_reply(
            MARKER,
            "first Cursor reply in hosted archive",
            hosted_events=lambda: {"events": [{"role": "assistant", "content_text": text} for text in served]},
            hook_rows=lambda: list(rows),
            resend=lambda: take_prompt(f"again {MARKER}"),
            declines=declines,
            timeout=2,
        )

    assert waited_on(raised.value) == PROVIDER_TURN
    assert declines == [ECHO, ECHO]


def test_a_repeat_the_archive_never_served_waits_and_blames_ingest(monkeypatch) -> None:
    rows, served, sends, take_prompt = _fake_cursor([ECHO])
    served.clear()
    monkeypatch.setattr(cursor_helm_product_e2e, "_wait_until", lambda read, **kw: wait_kind_poll(read, interval=0.05, **kw))

    with pytest.raises(RuntimeError, match="timed out waiting for first Cursor reply") as raised:
        cursor_helm_product_e2e.wait_for_marker_reply(
            MARKER,
            "first Cursor reply in hosted archive",
            hosted_events=lambda: {"events": []},
            hook_rows=lambda: list(rows),
            resend=lambda: pytest.fail("a reply the archive lacks is not a decline"),
            declines=[],
            timeout=0.3,
        )

    assert waited_on(raised.value) == LONGHOUSE_INGEST

"""The send response says what the provider answered for a slash command."""

from zerg.routers.session_chat import dispatched_command


def test_a_provider_answer_is_a_command_that_ran():
    ran = dispatched_command({"command": "rename", "turn_started": False})
    assert ran is not None and ran.name == "rename" and ran.ran is True and ran.turn_started is False
    started = dispatched_command({"command": "goal", "turn_started": True})
    assert started is not None and started.ran is True and started.turn_started is True


def test_a_typed_command_has_no_answer_yet():
    typed = dispatched_command({"command": "goal", "turn_started": None})
    assert typed is not None and typed.ran is False and typed.turn_started is None
    assert dispatched_command({"command": "goal"}).ran is False


def test_a_message_is_no_command():
    assert dispatched_command({"accepted": True}) is None
    assert dispatched_command(None) is None
    assert dispatched_command({"command": ""}) is None

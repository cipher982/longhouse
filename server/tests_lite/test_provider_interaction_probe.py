import hashlib
import json
from pathlib import Path

from zerg.qa import scripted_model_profiles


def test_scripted_model_receipt_binds_new_requests_after_the_snapshot(monkeypatch, tmp_path: Path) -> None:
    endpoint = "http://127.0.0.1:8123"
    script = tmp_path / "scenario.json"
    script.write_text('{"turns":[{"id":"current","match":"CURRENT","reply":"OK"}]}', encoding="utf-8")
    environment = {
        scripted_model_profiles.SCRIPTED_MODEL_BASE_URL_ENV: endpoint,
        scripted_model_profiles.SCRIPTED_MODEL_SCRIPT_ENV: str(script),
    }
    digest = hashlib.sha256(script.read_bytes()).hexdigest()
    earlier = [{"request_id": 1, "matched_turn_id": "previous-run", "status": "served"}]
    current = [*earlier, {"request_id": 2, "matched_turn_id": "current", "status": "served"}]
    responses = [
        {"scripted_model": {"endpoint": endpoint, "script_sha256": digest, "served_requests": len(earlier)}, "requests": earlier},
        {"scripted_model": {"endpoint": endpoint, "script_sha256": digest, "served_requests": len(current)}, "requests": current},
    ]

    class FakeResponse:
        def __enter__(self):
            return self

        def __exit__(self, *_args):
            return False

        def read(self):
            return json.dumps(responses.pop(0)).encode()

    def fake_urlopen(url, *, timeout):
        assert url == f"{endpoint}/_scripted_model/receipt"
        assert timeout == 5
        return FakeResponse()

    monkeypatch.setattr(scripted_model_profiles, "urlopen", fake_urlopen)

    request_start = scripted_model_profiles.scripted_model_receipt_snapshot(environment)[2]
    receipt = scripted_model_profiles.scripted_model_receipt(
        environment,
        requests_before=request_start,
    )

    assert receipt["served_requests"] == 1
    assert receipt["matched_turns"] == ["current"]
    assert receipt["request_window"] == {"after_request_id": 1, "through_request_id": 2}

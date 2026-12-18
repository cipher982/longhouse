from __future__ import annotations

import importlib.util
import io
import json
import sys
import urllib.error
from pathlib import Path
from unittest.mock import patch

import pytest


def _coverage() -> dict[str, object]:
    return {
        "complete": True,
        "unpublished_sessions": 0,
        "lagging_sessions": 0,
        "oldest_lag_seconds": None,
    }


def _module():
    path = Path(__file__).resolve().parents[2] / "eval" / "recall" / "run_eval.py"
    spec = importlib.util.spec_from_file_location("recall_eval", path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def test_default_quality_gate_matches_measured_ten_card_baseline():
    evaluator = _module()

    assert evaluator.DEFAULT_MAX_FALSE_NEGATIVE_RATE == 48 / 76
    assert evaluator.DEFAULT_MIN_RECALL_AT_5 == 27 / 76
    assert evaluator.DEFAULT_MIN_CATEGORY_HITS_AT_10 == {
        "exact": 18,
        "paraphrase": 5,
        "causal": 1,
        "supersession": 5,
    }
    assert evaluator.DEFAULT_MAX_P95_SECONDS == 2.5


def test_all_error_run_fails_every_quality_signal_and_the_gate():
    evaluator = _module()
    answerable = evaluator.Query("answer", "paraphrase", "where is it", ["gold"])
    absent = evaluator.Query("absent", "absent", "never happened", [])
    report = evaluator.Report(
        strategy="auto",
        results=[
            evaluator.Result(answerable, [], 0.1, error="503"),
            evaluator.Result(absent, [], 0.1, error="503"),
        ],
    )

    assert report.recall_at(5) == 0.0
    assert report.false_negative_rate() == 1.0
    assert report.correct_abstention_rate() == 0.0
    assert report.by_category() == {"absent": (0, 1), "paraphrase": (0, 1)}
    failures = report.gate_failures(max_false_negative_rate=0.671, min_recall_at_5=0.329)
    assert any("errored" in failure for failure in failures)


def test_healthy_run_passes_and_reports_one_embedding_space():
    evaluator = _module()
    query = evaluator.Query("answer", "paraphrase", "where is it", ["gold"])
    report = evaluator.Report(
        strategy="semantic",
        results=[
            evaluator.Result(
                query,
                ["gold-session"],
                0.02,
                lanes=("dense",),
                embedding_model="google/embeddinggemma-300m",
                embedding_dims=256,
                embedding_revision="a" * 40,
                projector="embeddings-a-256d-p3",
                coverage=_coverage(),
                server_commit="c" * 40,
            )
        ],
    )

    assert report.gate_failures(max_false_negative_rate=0.671, min_recall_at_5=0.329) == []
    assert report.embedding_metadata() == {
        "consistent": True,
        "model": "google/embeddinggemma-300m",
        "dims": 256,
        "revision": "a" * 40,
    }
    assert report.corpus_coverage_metadata()["lagging_sessions"] == {"min": 0, "max": 0}


def test_excluded_session_prefixes_remove_full_session_ids():
    evaluator = _module()

    assert evaluator._without_excluded_sessions(
        ["5595c356-f89d-48c1-bba5-9052eaf04d17", "kept-session"],
        {"5595c356"},
    ) == ["kept-session"]


def test_coverage_metadata_rejects_an_unbounded_publication_backlog():
    evaluator = _module()
    coverage = _coverage()
    coverage["unpublished_sessions"] = 101
    report = evaluator.Report(
        strategy="semantic",
        results=[evaluator.Result(evaluator.Query("q", "exact", "q", ["gold"]), [], 0.1, coverage=coverage)],
    )

    metadata = report.corpus_coverage_metadata()
    assert metadata["status"] == "incomplete"
    assert metadata["unpublished_sessions"] == {"min": 101, "max": 101}


def test_coverage_metadata_distinguishes_bounded_live_head_from_current():
    evaluator = _module()
    coverage = _coverage()
    coverage.update(
        {
            "complete": False,
            "lagging_sessions": 1,
            "oldest_lag_seconds": 1.0,
        }
    )
    report = evaluator.Report(
        strategy="semantic",
        results=[evaluator.Result(evaluator.Query("q", "exact", "q", ["gold"]), ["gold"], 0.1, coverage=coverage)],
    )

    assert report.corpus_coverage_metadata()["status"] == "bounded_head"


def test_category_regression_fails_the_release_gate_at_10():
    evaluator = _module()
    query = evaluator.Query("answer", "causal", "why", ["gold"])
    report = evaluator.Report(
        strategy="lexical",
        results=[
            evaluator.Result(
                query,
                [*[f"other-{i}" for i in range(9)], "gold-session"],
                0.02,
                server_commit="c" * 40,
            )
        ],
    )

    assert report.by_category(5) == {"causal": (0, 1)}
    assert report.by_category(10) == {"causal": (1, 1)}
    assert report.gate_failures(
        max_false_negative_rate=1.0,
        min_recall_at_5=0.0,
        min_category_hits_at_10={"causal": 2},
    ) == ["causal_hits_at_10 1/1 is below 2"]


def test_ten_card_baseline_counts_pass_their_exact_release_boundaries():
    module = _module()
    queries = [module.Query(id=str(index), category="exact", query=f"q{index}", gold_sessions=[f"gold-{index}"]) for index in range(76)]
    report = module.Report(
        strategy="lexical",
        results=[
            module.Result(
                query=query,
                returned=(
                    [query.gold_sessions[0]]
                    if index < 27
                    else ([f"miss-{index}-{rank}" for rank in range(9)] + [query.gold_sessions[0]] if index < 28 else [])
                ),
                latency_s=0.01,
                server_commit="a" * 40,
            )
            for index, query in enumerate(queries)
        ],
    )

    assert report.recall_at(5) == 27 / 76
    assert report.false_negative_rate() == 48 / 76
    assert (
        report.gate_failures(
            max_false_negative_rate=module.DEFAULT_MAX_FALSE_NEGATIVE_RATE,
            min_recall_at_5=module.DEFAULT_MIN_RECALL_AT_5,
        )
        == []
    )


def test_http_error_preserves_typed_response_detail():
    evaluator = _module()
    error = urllib.error.HTTPError(
        "https://example.test/api/agents/recall",
        503,
        "Service Unavailable",
        hdrs=None,
        fp=io.BytesIO(b'{"detail":{"code":"catalog_unavailable"}}'),
    )

    with (
        patch.object(evaluator.urllib.request, "urlopen", side_effect=error),
        pytest.raises(ValueError, match="catalog_unavailable"),
    ):
        evaluator.search_recall(
            "query",
            base_url="https://example.test",
            token="test-token",
            limit=10,
            days=365,
            mode="lexical",
            expected_sha="a" * 40,
        )


def test_a_search_restart_503_is_retried_once_after_retry_after():
    evaluator = _module()

    def unavailable(*_args, **_kwargs):
        raise urllib.error.HTTPError(
            "https://example.test/api/agents/recall",
            503,
            "Service Unavailable",
            hdrs={"Retry-After": "0"},
            fp=io.BytesIO(b'{"detail":{"code":"search_unavailable"}}'),
        )

    with (
        patch.object(evaluator.urllib.request, "urlopen", side_effect=unavailable) as urlopen,
        pytest.raises(ValueError, match="search_unavailable"),
    ):
        evaluator.search_recall(
            "query",
            base_url="https://example.test",
            token="test-token",
            limit=10,
            days=365,
            mode="lexical",
            expected_sha="a" * 40,
        )
    assert urlopen.call_count == 2


def test_expansion_prompts_omit_labels_and_identifiers(monkeypatch, capsys):
    evaluator = _module()
    query = evaluator.Query("revealing-id", "causal", "what happened", ["gold-session"], "revealing note")
    monkeypatch.setattr(evaluator, "load_queries", lambda: ([query], {"excluded"}))
    monkeypatch.setattr(sys, "argv", ["run_eval.py", "--export-prompts"])
    assert evaluator.main() == 0
    assert json.loads(capsys.readouterr().out) == {"q001": "what happened"}


@pytest.mark.parametrize(
    "bad", [{}, {"q001": []}, {"q001": [" "]}, {"q001": ["ORIGINAL"]}, {"q001": ["a", " a "]}, {"q001": list("abcdefghijkl")}]
)
def test_expansions_must_cover_every_prompt_with_one_to_eleven_distinct_alternates(bad):
    with pytest.raises(ValueError):
        _module()._validate_expansions({"q001": "original"}, bad)


def test_fusion_deduplicates_each_ballot_and_caps_the_union():
    evaluator = _module()
    rankings = [["a", "a", "shared", *list("cdefghijkl")], ["b", "shared"]]
    fused = evaluator._fuse(rankings, 10)
    assert fused[:3] == ["shared", "a", "b"]
    assert len(set(fused)) == len(fused) == 10


def test_compare_retrieval_pairs_prompts_and_gates_each_subquery(tmp_path, monkeypatch, capsys):
    evaluator = _module()
    query = evaluator.Query("label", "exact", "original", ["gold"])
    monkeypatch.setattr(evaluator, "load_queries", lambda: ([query], {"excluded"}))
    monkeypatch.setattr(evaluator, "DEFAULT_MIN_CATEGORY_HITS_AT_10", {"exact": 1})
    monkeypatch.setenv("LONGHOUSE_EVAL_TOKEN", "fixture")
    expansions = tmp_path / "expansions.json"
    expansions.write_text(json.dumps({"q001": ["a", "b"]}))
    sha = "a" * 40
    argv = ["run_eval.py", "--expansions", str(expansions), "--workers", "2", "--expected-sha", sha, "--json"]
    monkeypatch.setattr(sys, "argv", argv)

    def search(text, *, mode, **params):
        if text == "b" and mode == "auto":
            raise ValueError("incomplete coverage")
        return {
            "lanes": ["lexical"] if mode == "lexical" else ["lexical", "dense"],
            "results": [{"session_id": "excluded-session"}, {"session_id": "gold-session"}],
            "coverage": _coverage(),
            "degraded": [{"code": "search_cut_short"}] if text == "a" else [],
            "_diagnostics": {"server_commit": sha, "embedding_model": "test", "projector": "test"},
        }

    with patch.object(evaluator, "search_recall", side_effect=search) as requests:
        assert evaluator.main() == 1
    output = json.loads(capsys.readouterr().out)
    assert output["workers"] == 2
    assert output["searches_per_multi_prompt"] == [3]
    arms = output["arms"]
    for mode in ("lexical", "auto"):
        assert sorted(c.args[0] for c in requests.call_args_list if c.kwargs["mode"] == mode) == ["a", "b", "original", "original"]
        assert arms[f"{mode}_single"]["gate"] == "pass"
        assert arms[f"{mode}_single"]["cut_short"] == 0
    assert arms["lexical_multi"]["gate"] == "pass"
    assert arms["lexical_multi"]["queries"][0]["returned"] == ["gold-ses"]
    assert arms["lexical_multi"]["cut_short"] == 1
    assert arms["lexical_multi"]["metadata"]["corpus_coverage"]["response_count"] == 3
    assert arms["auto_multi"]["gate"] == "fail"
    assert arms["auto_multi"]["errors"] == 1
    assert arms["auto_multi"]["recall_at_10"] == 0

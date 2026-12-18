# Recall Evaluation

Measures whether recall finds evidence that exists. Latency is measured
elsewhere; this answers the question benchmarks cannot: **when the answer is in
history, does search return it?**

That is the failure from the cross-session recall postmortem (a private spec, since deleted): an agent
concluded nothing existed when the answer was sitting in an earlier session.

## Why this exists

Ranking benchmarks compare a change against the previous ranking, which only
detects regressions. They cannot tell you whether the ranking is any good. Every
retrieval decision so far — candidate ceilings, recency bounds, whether to add
embeddings — has been argued from latency numbers and BM25 self-agreement. This
set makes retrieval quality falsifiable.

## Labelling method

Gold labels are mechanically derived, not judged:

1. Find a session using a **distinctive exact term** it certainly contains
   (`crisismerge`, `kopia`, `--codex-bin`).
2. Confirm the returned evidence really covers the topic.
3. Write the query as a **paraphrase that omits those exact terms**.

The query therefore cannot be answered by matching the string that located the
gold. That is the paraphrase gap, and it is what dense retrieval is supposed to
close. Labels stay defensible because "session X contains the ADB setup" is a
fact about the corpus rather than an opinion about relevance.

`absent` queries are the opposite control: plausible, on-topic, and answered by
nothing in the corpus. They exist because a retriever that returns something for
everything is as broken as one that returns nothing.

## Categories

| category | asks | catches |
| --- | --- | --- |
| `exact` | identifiers, flags, errors | dense retrieval regressing lexical strengths |
| `paraphrase` | "have we done X?" in other words | the postmortem failure |
| `causal` | "why did we reject X?" | whether summaries earn their keep |
| `supersession` | "what is it *now*?" | stale answers winning |
| `absent` | things that never happened | false confidence |

## Metrics

`false_negative_rate` is the release gate: answer-present queries where no gold
session appeared. Recall@k is diagnostic — it says how much better a reranker
could do, since a reranker cannot recover what first-stage retrieval missed.

## Running

```bash
python eval/recall/run_eval.py --strategy lexical
python eval/recall/run_eval.py --strategy semantic
python eval/recall/run_eval.py --strategy auto --expected-sha "$SHIPPED_SHA" --verbose
python eval/recall/run_eval.py --strategy auto --warmup --json   # what `make recall-eval` runs
```

Requires a device token at `~/.longhouse/machine/device-token`, or
`LONGHOUSE_EVAL_TOKEN` and `LONGHOUSE_EVAL_URL`.

The command is a release gate, not a reporting-only benchmark. It requests 10
results and exits nonzero for any request error, incorrect lane attribution,
more than 48 misses in 76 answerable queries, recall@5 below 27/76, a
regression against its category floors at k=10 (exact 18, paraphrase 5,
causal 1, supersession 5), or a scored-pass p95 above 2.5 s. The floors and
their arithmetic (raised 2026-12-08) are beside the constants in
`run_eval.py`. `--warmup` first runs every query once unscored: the scored
pass then measures ranking rather than page-cache state, while the cold pass's
errors still fail the run and its latency is reported. A search that searchd
cut short at its deadline is counted per pass (`cut_short`), so a score that
moved because the walk ran out of time is visible. JSON output includes
per-query gold rank, returned sessions and latency, and
the exact endpoint, git SHA, query-set digest, thresholds, lane contract, and
embedding model/revision observed from the live response.
For dense strategies it also requires a durable cutover certificate and either
a current corpus or a live head bounded to 100 sessions and five minutes on
every response. It records the projector, certificate and catalog watermark,
head lag and per-query error details. An out-of-bounds head or mixed embedding
space/projector fails the run.
Every response must also report the exact serving commit requested with
`--expected-sha` (the evaluator checkout SHA by default), so a split deployment
cohort cannot produce one blended quality score.

## Compare single and expanded queries

Run `uv run --no-project python eval/recall/run_eval.py --export-prompts` and
give an agent only the resulting JSON. Save its alternate searches in a JSON
object with the same keys, for example `{"q001": ["first alternative", "second alternative"]}`.
Each prompt needs 1–11 distinct alternatives. The evaluator adds the original.

```bash
uv run --no-project python eval/recall/run_eval.py --expansions "$FILE" --workers 4 --expected-sha "$SHIPPED_SHA" --json
```

This compares lexical and hybrid (`auto`) search with and without the same
alternatives. Use `--strategy lexical` to run only the lexical pair. The evaluator
rotates the order for each prompt. It combines session rankings by reciprocal
rank fusion (k=10), counts each session once per search and keeps ten cards
by default. It measures wall time for the searches and fusion. Account for the
agent's generation time and cost separately.

The JSON includes the expansion file hash, searches per prompt and each arm's
scores. A failed search counts as a miss for the whole prompt in that arm.
Each arm runs the usual gates and any failure makes the command exit nonzero.

## Rules

**Label before implementing.** Queries added after seeing a strategy's results
are tuning, not evaluation.

**Exclude the sessions that built this.** Work on recall discusses recall, so
those sessions match everything about retrieval and would inflate every score.
`excluded_sessions` in `queries.jsonl` holds them.

**Gold is a session id today.** When trace boundaries exist, gold becomes a trace
id and recall gets stricter — a session can be 8,000 events, so finding the right
session is a weaker claim than finding the right moment.

## Historical results: partial-corpus lexical vs. hybrid (2026-07-26)

These measurements predate the full-corpus 89-query gate above. The
`mode=auto` endpoint default fuses lexical (storage-v2/searchd FTS) with dense
episode embeddings (Qwen3-8B, 256 dims, one vector per user-request episode) via
reciprocal rank fusion. `run_eval.py` always calls the endpoint default, so both
rows below come from the same script — the only variable is whether the dense
lane behind it has embeddings to draw on.

|                        | lexical-only baseline | hybrid, ~93% of corpus embedded |
| ---------------------- | ---------------------:| --------------------------------:|
| false 'nothing found'  | 73.7%                 | 67.1%                            |
| exact                  | 17-18/27              | 17/27                            |
| paraphrase             | 1/24 (4%)             | 5/24 (21%)                       |
| causal                 | 0/15                  | 1/15                             |
| supersession           | 1/10                  | 2/10                             |
| absent                 | 1/13                  | 1/13                             |

Paraphrase recall, the failure mode from that postmortem,
improved 5x. Exact-match held steady, confirming dense search didn't regress
lexical's strength on identifiers/flags. Causal and supersession moved off a
0-signal floor. This is real, measured improvement, not a fix: paraphrase/causal
recall is still under 25%. Full implementation history (chunking design, the
storage-v2 rebuild after the legacy archive DB turned out to be empty, two Sol
review passes, and the backfill bugs found finishing it) lived in a private
design doc, deleted once this section captured the result.

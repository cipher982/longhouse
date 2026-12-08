#!/usr/bin/env python3
"""One real-model turn per provider, then the transcript census on what each wrote.

    provider_live_turns.py SCRATCH_DIR [--providers codex,claude,...] [--report FILE]

Runs the provider CLIs on PATH headless, each in its own HOME under SCRATCH_DIR, with one tool call forced: the model must run a
shell command whose output it cannot guess (a hash of a fresh nonce) and reply with that output. A turn passes when the CLI exits 0
and its reply holds the hash. Then `transcript_census.py check` runs on that provider's transcript directory. This catches what the
scripted fake model cannot: a provider API change, a changed model reply format, a transcript shape the fake never writes.

Claude uses ANTHROPIC_API_KEY directly and Antigravity GEMINI_API_KEY (agy's own API-key sign-in). Codex, OpenCode, Pi and OMP
go through OpenRouter (OPENROUTER_API_KEY). Cursor's CLI reaches only Cursor's servers, so it signs in with a Cursor user API key
(CURSOR_API_KEY) and uses that account's default model unless CONSOLE_QA_CURSOR_MODEL names one. Other models come from the
environment (the repo's CONSOLE_QA_*_MODEL variables); a provider whose key or model is unset or blank is a failure, not a skip.
`--report` writes {provider: "ok" | why it failed} as JSON for scripts/ci/provider_bump.py. A key a release added to a
classified shape passes the census; with `--accepted-keys-dir` its shapes go to `census-keys-live-<provider>.json` there,
which the nightly's bump records in the shape catalog when that provider's pin moves.
"""

import argparse
import hashlib
import json
import os
import secrets
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TIMEOUT_S = 300
# Where each CLI keeps its transcripts under HOME: the census input.
TRANSCRIPTS = {
    "claude": ".claude/projects",
    "codex": ".codex/sessions",
    "opencode": ".local/share/opencode",
    "pi": ".pi",
    "omp": ".omp",
    "cursor": ".cursor",  # chats/<hash>/<id>/store.db and projects/<slug>/agent-transcripts
    # The census keeps transcript_full.jsonl and skips the truncated transcript.jsonl beside it.
    "antigravity": ".gemini/antigravity-cli/brain",
}


def required(var: str) -> str:
    """An environment value the turn needs. A blank one counts as unset: Actions passes a missing secret as ""."""
    value = os.environ.get(var, "")
    if not value.strip():
        raise KeyError(var)
    return value


def openrouter_model(var: str) -> str:
    return required(var).removeprefix("openrouter/")  # the id OpenRouter itself uses


def command(provider: str, prompt: str, home: Path) -> tuple[list[str], dict[str, str]]:
    """The headless argv and the extra environment for one provider."""
    if provider not in TRANSCRIPTS:
        raise ValueError(f"no live turn for provider {provider!r} (providers: {', '.join(TRANSCRIPTS)})")
    if provider == "claude":
        key, model = required("ANTHROPIC_API_KEY"), required("CONSOLE_QA_ANTHROPIC_MODEL")
        return ["claude", "-p", prompt, "--model", model, "--allowedTools", "Bash"], {"ANTHROPIC_API_KEY": key}
    if provider == "cursor":
        key = required("CURSOR_API_KEY")
        model = os.environ.get("CONSOLE_QA_CURSOR_MODEL", "").strip()
        # --force runs the shell command without an approval prompt, --trust skips the workspace trust prompt (headless
        # only), and --sandbox disabled keeps the turn from depending on the runner supporting Cursor's sandbox. The key goes
        # by environment so it never shows in a process list.
        argv = ["cursor-agent", "--print", "--output-format", "text", "--force", "--trust", "--sandbox", "disabled"]
        return [*argv, *(["--model", model] if model else []), prompt], {"CURSOR_API_KEY": key}
    if provider == "antigravity":
        key, model = required("GEMINI_API_KEY"), required("CONSOLE_QA_ANTIGRAVITY_MODEL")
        # agy signs in with the key only when its own settings name the provider; otherwise it falls back to browser OAuth.
        (home / ".gemini" / "antigravity-cli").mkdir(parents=True)
        (home / ".gemini" / "antigravity-cli" / "settings.json").write_text('{"modelProvider": "gemini"}\n')
        # Print mode shows no first-run consent screen; without the bypass flag it denies the shell tool instead of asking.
        return ["agy", "-p", prompt, "--model", model, "--dangerously-skip-permissions"], {"GEMINI_API_KEY": key}
    key = {"OPENROUTER_API_KEY": required("OPENROUTER_API_KEY")}
    if provider == "codex":
        model = openrouter_model("CONSOLE_QA_OPENCODE_MODEL")
        (home / ".codex").mkdir(parents=True)
        (home / ".codex" / "config.toml").write_text(
            f'model_provider = "openrouter"\nmodel = "{model}"\n\n[model_providers.openrouter]\nname = "OpenRouter"\n'
            'base_url = "https://openrouter.ai/api/v1"\nenv_key = "OPENROUTER_API_KEY"\nwire_api = "responses"\n'
        )
        # The runner cannot start Codex's bubblewrap sandbox, and the command is the one we asked for.
        return ["codex", "exec", "--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox", prompt], key
    if provider == "opencode":
        return ["opencode", "run", "--model", "openrouter/" + openrouter_model("CONSOLE_QA_OPENCODE_MODEL"), prompt], key
    if provider == "pi":
        return ["pi", "-p", prompt, "--model", required("CONSOLE_QA_PI_MODEL")], key
    return ["omp", "-p", prompt, "--model", required("CONSOLE_QA_OMP_MODEL")], {**key, "OMP_SKIP_SETUP": "1"}


def run_provider(provider: str, scratch: Path, accepted_keys_dir: Path | None = None) -> str | None:
    """Returns None when the turn and the census passed, else why not."""
    nonce = secrets.token_hex(8)
    expected = hashlib.sha1(nonce.encode()).hexdigest()[:10]
    prompt = (
        f"Use your shell tool to run exactly this command: printf %s {nonce} | sha1sum | cut -c1-10\n"
        "Then reply with only the 10 characters it printed. Do not guess them."
    )
    home = scratch / provider / "home"
    work = scratch / provider / "work"
    work.mkdir(parents=True)
    home.mkdir()
    argv, extra = command(provider, prompt, home)
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "LANG": "C.UTF-8", "CI": "1", "TERM": "dumb", **extra}
    try:
        done = subprocess.run(argv, cwd=work, env=env, capture_output=True, text=True, timeout=TIMEOUT_S, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        return f"turn did not finish in {TIMEOUT_S} s"
    (scratch / provider / "stdout.txt").write_text(done.stdout)
    (scratch / provider / "stderr.txt").write_text(done.stderr)
    print(f"--- {provider}: exit {done.returncode}\n{done.stdout[-600:]}\n{done.stderr[-600:]}")
    if done.returncode != 0:
        return f"exit {done.returncode}"
    if expected not in done.stdout:
        return f"the reply does not hold the command's output {expected}: the tool call did not happen or its result was lost"
    accept = ["--accept-new-keys", str(accepted_keys_dir / f"census-keys-live-{provider}.json")] if accepted_keys_dir else []
    check = subprocess.run(
        [
            sys.executable,
            str(ROOT / "scripts/qa/transcript_census.py"),
            "check",
            "--provider",
            provider,
            *accept,
            str(home / TRANSCRIPTS[provider]),
        ],
        capture_output=True,
        text=True,
    )
    print(check.stdout + check.stderr)
    return None if check.returncode == 0 else f"transcript census exit {check.returncode}"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("scratch", type=Path)
    parser.add_argument("--providers", default=",".join(TRANSCRIPTS))
    parser.add_argument("--report", type=Path)
    parser.add_argument("--accepted-keys-dir", type=Path)
    args = parser.parse_args()
    results = {}
    for provider in args.providers.split(","):
        try:
            why = run_provider(provider, args.scratch, args.accepted_keys_dir)
        except KeyError as exc:
            why = f"{exc.args[0]} is not set"
        except ValueError as exc:
            why = str(exc)
        print(f"{provider}: {'ok' if why is None else 'FAILED: ' + why}", flush=True)
        results[provider] = "ok" if why is None else why
        if args.report:
            args.report.write_text(json.dumps(results, indent=2) + "\n")
    return 0 if all(value == "ok" for value in results.values()) else 1


if __name__ == "__main__":
    raise SystemExit(main())

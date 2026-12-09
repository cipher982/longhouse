#!/usr/bin/env python3
"""A stand-in `omp` for simlab's Console scenario: OMP's RPC stream, replayed.

The real Machine Agent launches this as `omp --mode rpc` for a Console turn. It
answers the RPC commands the engine sends and streams each prompt's reply the
way stock OMP 19.4.9 does on the scripted model (captured on cube-proof,
2026-12-09, `engine/tests/fixtures/omp_rpc/first-chunk-in-message-start.jsonl`):

- every event is built from the partial message, so the assistant
  `message_start` already holds the first chunk that the first `text_delta`
  then sends again;
- every `message_update` restates the whole message so far.

The reply is the prompt's first word followed by `SIMLAB_OMP_REPLY_WORDS`
filler words, streamed `SIMLAB_OMP_CHUNK_WORDS` words per delta every
`SIMLAB_OMP_CHUNK_SECONDS`, so a client has time to be looked at mid-stream.
- a new session writes no native file until its first turn ends (checked on
  the same host), so that turn's prompt is not in the transcript while the
  reply streams; later turns append as they go.
"""

from __future__ import annotations

import json
import os
import sys
import threading
import time
import uuid
from datetime import datetime
from datetime import timezone

args = sys.argv[1:]
if "--help" in args:
    print("      --no-ui          With --mode rpc: run extensions headless")
    sys.exit(0)
if "--version" in args:
    print("omp/19.4.9")
    sys.exit(0)

REPLY_WORDS = int(os.environ.get("SIMLAB_OMP_REPLY_WORDS", "240"))
CHUNK_WORDS = int(os.environ.get("SIMLAB_OMP_CHUNK_WORDS", "8"))
CHUNK_SECONDS = float(os.environ.get("SIMLAB_OMP_CHUNK_SECONDS", "0.5"))


def now() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


if "--resume" in args:
    source = args[args.index("--resume") + 1]
    with open(source, encoding="utf-8") as stream:
        native_id = json.loads(stream.readline())["id"]
else:
    session_dir = args[args.index("--session-dir") + 1] if "--session-dir" in args else os.path.join(
        os.environ.get("HOME", "/tmp"), ".omp", "agent", "sessions"
    )
    os.makedirs(session_dir, exist_ok=True)
    native_id = str(uuid.uuid4())
    source = os.path.join(session_dir, datetime.now(timezone.utc).strftime("%Y-%m-%dT%H-%M-%S-000Z") + f"_{native_id}.jsonl")

write_lock = threading.Lock()
cancelled = threading.Event()


def out(event: dict) -> None:
    with write_lock:
        print(json.dumps(event, separators=(",", ":")), flush=True)


unwritten: list[dict] = []


def append_native(message: dict) -> None:
    if not os.path.exists(source):
        unwritten.append(message)
    else:
        write_native(message)


def flush_native() -> None:
    if not unwritten:
        return
    messages = list(unwritten)
    unwritten.clear()
    for message in messages:
        write_native(message)


def write_native(message: dict) -> None:
    if not os.path.exists(source):
        with open(source, "x", encoding="utf-8") as stream:
            header = {"type": "session", "version": 3, "id": native_id, "timestamp": now(), "cwd": os.getcwd()}
            stream.write(json.dumps(header, separators=(",", ":")) + "\n")
    with open(source, "a", encoding="utf-8") as stream:
        entry = {"type": "message", "id": message["id"], "timestamp": message["timestamp"], "message": message}
        stream.write(json.dumps(entry, separators=(",", ":")) + "\n")


def assistant(text: str, message_id: str, stop: str | None = None) -> dict:
    message = {"id": message_id, "role": "assistant", "content": [{"type": "text", "text": text}], "timestamp": now()}
    if stop:
        message["stopReason"] = stop
    return message


def run_turn(prompt: str) -> None:
    user = {"id": str(uuid.uuid4()), "role": "user", "content": [{"type": "text", "text": prompt}], "timestamp": now()}
    out({"type": "agent_start"})
    out({"type": "turn_start"})
    out({"type": "message_start", "message": user})
    out({"type": "message_end", "message": user})
    append_native(user)
    first = (prompt.split() or ["REPLY"])[0]
    words = [first] + [f"w{index:03d}" for index in range(REPLY_WORDS)]
    chunks = [" ".join(words[i : i + CHUNK_WORDS]) + " " for i in range(0, len(words), CHUNK_WORDS)]
    chunks[-1] = chunks[-1].rstrip()
    message_id = str(uuid.uuid4())
    # Stock OMP: the queued `message_start` is serialized after the provider
    # wrote the first chunk into the partial message.
    out({"type": "message_start", "message": assistant(chunks[0], message_id)})
    text = chunks[0]
    out({"type": "message_update", "message": assistant(text, message_id),
         "assistantMessageEvent": {"type": "text_start", "contentIndex": 0}})
    out({"type": "message_update", "message": assistant(text, message_id),
         "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": chunks[0]}})
    for chunk in chunks[1:]:
        if cancelled.wait(CHUNK_SECONDS):
            break
        text += chunk
        out({"type": "message_update", "message": assistant(text, message_id),
             "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": chunk}})
    stop = "aborted" if cancelled.is_set() else "stop"
    out({"type": "message_update", "message": assistant(text, message_id),
         "assistantMessageEvent": {"type": "text_end", "contentIndex": 0, "content": text}})
    final = assistant(text, message_id, stop)
    out({"type": "message_end", "message": final})
    append_native(final)
    out({"type": "turn_end", "message": final, "toolResults": []})
    flush_native()
    out({"type": "agent_end", "isTerminal": True, "willContinue": False})
    cancelled.clear()


out({"type": "ready"})
turn: threading.Thread | None = None
for line in sys.stdin:
    command = json.loads(line)
    kind = command.get("type")
    reply = {"id": command.get("id"), "type": "response", "command": kind, "success": True}
    if kind == "get_state":
        busy = turn is not None and turn.is_alive()
        reply["data"] = {"sessionId": native_id, "sessionFile": source, "hasPendingAsyncWork": False, "isStreaming": busy}
        out(reply)
    elif kind == "prompt":
        out(reply)
        turn = threading.Thread(target=run_turn, args=(command.get("message") or "",), daemon=True)
        turn.start()
    elif kind == "abort":
        cancelled.set()
        out(reply)
    else:
        out(reply)
if turn is not None:
    turn.join(timeout=5)

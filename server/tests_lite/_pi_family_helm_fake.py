"""A fake Longhouse for the Pi-family Helm producers: the executables they launch and the Runtime Host they call.

The real producer ``main`` runs against it, so a change to a body's control flow or evidence shape shows without a provider.
It does NOT exercise shipping, ingest or the engine's parsers: the shipper commands do nothing and the host serves events
read straight from the fake provider's own files. A green run is no coverage of those.

It encodes a reading of the engine. Each behaviour taken from engine source names the file and function it was read
from, so it can be checked there. Run as a script it is both ``longhouse`` and ``longhouse-engine``.
"""

from __future__ import annotations

import contextlib
import hashlib
import http.server
import json
import os
import queue
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request
import uuid
from collections.abc import Callable
from collections.abc import Mapping
from datetime import UTC
from datetime import datetime
from pathlib import Path
from typing import Any

# How long the scripted model spends in one tool call of a step task, and in the one tool call of a busy turn.
STEP_SECONDS = 0.6
BUSY_SECONDS = 2.0
# No fake process outlives this, whatever happened to the test that started it.
MAX_LIFETIME_SECONDS = 600
# Faults, comma separated: ``exit_after:<n>`` kills the launcher and its provider once the n-th turn has ended;
# ``steer_as_follow_up`` holds a steer until the turn it was sent into is over (as the engine's qa_fault seam does).
# That one, and the engine's faults that end a run at their target (a send and a terminate that do nothing), a
# launcher also takes from the engine's own LONGHOUSE_QA_FAULT, and then leaves the engine's receipt.
FAULT_ENV = "LONGHOUSE_FAKE_HELM_FAULT"
_REPLY = re.compile(r"reply (?:only )?with (?:exactly )?([A-Za-z0-9_]+)", re.IGNORECASE)
_RECALL = re.compile(r"context phrase that starts with ([A-Z_]+_)\..*then ([A-Za-z0-9_]+), and nothing else", re.DOTALL)
_STEP_TASK = re.compile(r"Task (\S+): run each")
_ID_KEY = {"omp": "native_session_id", "pi": "provider_session_id"}


def _faults() -> set[str]:
    return set(os.environ.get(FAULT_ENV, "").split(","))


def _now() -> str:
    return datetime.now(UTC).isoformat()


def _write_json(path: Path, value: object) -> None:
    temporary = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    temporary.write_text(json.dumps(value, sort_keys=True) + "\n", encoding="utf-8")
    temporary.replace(path)


def _birth(pid: int) -> str | None:
    """A process's start time as the producers read it (their ``_process_record`` runs this same ``ps``)."""

    fields = subprocess.run(
        ["ps", "-o", "pid=", "-o", "pgid=", "-o", "lstart=", "-p", str(pid)], capture_output=True, text=True, check=False
    )
    parts = fields.stdout.strip().split(None, 2)
    return parts[2].strip() if len(parts) >= 3 else None


def _alive(pid: object) -> bool:
    if not isinstance(pid, int) or pid <= 0:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _round_trip(socket_path: str, frame: dict[str, Any]) -> dict[str, Any]:
    """One command frame to a launcher and its one-line answer (engine/src/helm_control.rs: round_trip)."""

    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as channel:
        channel.settimeout(10)
        channel.connect(socket_path)
        channel.sendall((json.dumps(frame) + "\n").encode())
        answer = b""
        while not answer.endswith(b"\n"):
            chunk = channel.recv(65536)
            if not chunk:
                break
            answer += chunk
    if not answer:
        raise OSError("the channel closed without an answer")
    return json.loads(answer.decode())


def _command_frame(state: dict[str, Any], kind: str, text: str | None = None) -> dict[str, Any]:
    """The frame a control command is, built from a launcher's state (engine/src/pi_helm_control.rs: dispatch_with_attachments)."""

    id_key = _ID_KEY[state["provider"]]
    frame = {
        "kind": kind,
        "auth_token": state["channel_token"],
        "session_id": state["session_id"],
        id_key: state[id_key],
        "connection_id": state["connection_id"],
        "lease_generation": state["lease_generation"],
    }
    if text is not None:
        frame["text"] = text
    return frame


def _post(url: str, path: str, payload: dict[str, Any]) -> None:
    request = urllib.request.Request(
        f"{url.rstrip('/')}{path}", data=json.dumps(payload).encode(), method="POST", headers={"Content-Type": "application/json"}
    )
    urllib.request.urlopen(request, timeout=10).close()


# ---------------------------------------------------------------------------------------------------------------------
# The launcher: `longhouse omp|pi`, the process that owns one provider and its channel.


def _read_model_profile(provider: str) -> dict[str, str] | None:
    if provider == "omp":
        path = Path(os.environ.get("HOME") or "") / ".omp" / "agent" / "models.yml"
        try:
            text = path.read_text(encoding="utf-8")
        except OSError:
            return None
        fields = {
            "provider": re.search(r"^  ([^:\n]+):\s*$", text, re.MULTILINE),
            "base_url": re.search(r'^\s+baseUrl:\s*"([^"]+)"', text, re.MULTILINE),
            "api_key": re.search(r'^\s+apiKey:\s*"([^"]+)"', text, re.MULTILINE),
            "model": re.search(r"^\s+- id:\s*(\S+)", text, re.MULTILINE),
        }
        if not all(fields.values()):
            return None
        return {name: match.group(1) for name, match in fields.items() if match is not None}

    path = Path(os.environ.get("PI_CODING_AGENT_DIR") or "") / "models.json"
    try:
        payload = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    provider_name = str(os.environ.get("LONGHOUSE_PI_PROVIDER") or "openrouter")
    provider_config = (payload.get("providers") or {}).get(provider_name)
    if not isinstance(provider_config, Mapping):
        return None
    models = provider_config.get("models")
    model = models[0] if isinstance(models, list) and models else {}
    if not isinstance(model, Mapping):
        return None
    return {
        "provider": provider_name,
        "base_url": str(provider_config.get("baseUrl") or ""),
        "api_key": str(provider_config.get("apiKey") or ""),
        "model": str(model.get("id") or ""),
    }


def _local_chat_completions_url(profile: Mapping[str, str] | None) -> str | None:
    if profile is None:
        return None
    parsed = urllib.parse.urlsplit(profile.get("base_url", ""))
    if parsed.scheme != "http" or parsed.hostname not in {"127.0.0.1", "localhost", "::1"}:
        return None
    return profile["base_url"].rstrip("/") + "/chat/completions"


def _prior_assistant_messages(path: Path) -> list[dict[str, str]]:
    messages: list[dict[str, str]] = []
    try:
        rows = path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return messages
    for line in rows:
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        message = row.get("message") if isinstance(row, dict) else None
        if not isinstance(message, dict) or message.get("role") != "assistant":
            continue
        content = message.get("content")
        text = "\n".join(
            str(part.get("text"))
            for part in content or []
            if isinstance(part, dict) and part.get("type") == "text" and isinstance(part.get("text"), str)
        )
        if text:
            messages.append({"role": "assistant", "content": text})
    return messages


class _Launcher:
    def __init__(self, provider: str, *, url: str, cwd: str, model: str, resume_session: str | None) -> None:
        self.provider = provider
        self.id_key = _ID_KEY[provider]
        self.url = url
        self.model = model or "fake/model"
        self.model_profile = _read_model_profile(provider)
        self.scripted_model_url = _local_chat_completions_url(self.model_profile)
        self.model_messages: list[dict[str, Any]] = []
        self._record_model_auth_receipt()
        home = Path(os.environ["LONGHOUSE_HOME"])
        self.state_dir = home / "managed-local" / f"{provider}-helm"
        self.state_dir.mkdir(parents=True, exist_ok=True)
        self.session_dir = (
            Path(os.environ["LONGHOUSE_OMP_SESSION_DIR"]) if provider == "omp" else Path(os.environ["PI_CODING_AGENT_DIR"]) / "sessions"
        )
        self.session_dir.mkdir(parents=True, exist_ok=True)
        self.lock = threading.RLock()
        self.prompts: queue.Queue[str] = queue.Queue()
        self.stop = threading.Event()
        self.busy = False
        self.steer: str | None = None
        self.held_steer: str | None = None
        self.abort = False
        self.terminate_requested = False
        # Held by the channel from taking a command to writing its answer (`_serve_channel`).
        self.answering = threading.Lock()
        self.turns = 0
        self.leaf: str | None = None
        prior: dict[str, Any] = {}
        if resume_session is not None:
            try:
                prior = json.loads((self.state_dir / f"{resume_session}.json").read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError):
                raise SystemExit(f"{provider} Helm session {resume_session} has no state to resume") from None
            # One session has one execution owner (engine/src/pi_helm_launcher.rs: launch_lock; omp_helm_launcher.rs: launch_lock_in).
            if prior.get("status") != "stopped" and _alive(prior.get("launcher_pid")):
                raise SystemExit(f"{provider} Helm session {resume_session} is already attached or resuming")
            self.leaf = self._last_entry_id(Path(prior["session_file"]))
            self.model_messages.extend(_prior_assistant_messages(Path(prior["session_file"])))
        session_id = resume_session or str(uuid.uuid4())
        native_id = prior.get(self.id_key) or str(uuid.uuid4())
        self.provider_process = subprocess.Popen([sys.executable, "-c", f"import time; time.sleep({MAX_LIFETIME_SECONDS})"])
        self.socket_path = self.state_dir / f"{session_id[:8]}.sock"
        self.socket_path.unlink(missing_ok=True)
        self.server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.server.bind(str(self.socket_path))
        self.server.listen(8)
        # The state file a launcher keeps (engine/src/pi_helm_launcher.rs: PiHelmStateFile; omp_helm_launcher.rs: OmpHelmStateFile).
        self.state: dict[str, Any] = {
            "schema_version": 1,
            "session_id": session_id,
            "run_id": str(uuid.uuid4()),
            "provider": provider,
            "model": self.model,
            self.id_key: native_id,
            "session_file": prior.get("session_file") or self._new_session_file(native_id),
            "session_dir": str(self.session_dir),
            "cwd": cwd,
            "socket_path": str(self.socket_path),
            "channel_token": uuid.uuid4().hex,
            "connection_id": str(uuid.uuid4()),
            "lease_generation": str(uuid.uuid4()),
            "launcher_pid": os.getpid(),
            "launcher_process_start_time": _birth(os.getpid()),
            "provider_pid": self.provider_process.pid,
            "provider_process_start_time": _birth(self.provider_process.pid),
            "status": "ready",
            "phase": "idle",
            "ready": True,
            "terminal_state": None,
            "terminal_reason": None,
            "exit_code": None,
            "started_at": _now(),
            "updated_at": _now(),
        }
        if provider == "omp":
            self.state.update(
                agent_end_observed=False,
                agent_end_is_terminal=None,
                agent_end_is_terminal_present=False,
                agent_end_will_continue=None,
                agent_end_will_continue_present=False,
                live_turn_seq=int(prior.get("live_turn_seq") or 0),
            )

    def _record_model_auth_receipt(self) -> None:
        report_path = os.environ.get("LONGHOUSE_FAKE_MODEL_AUTH_RECEIPT")
        if not report_path:
            return
        api_key = os.environ.get("OPENROUTER_API_KEY")
        profile = self.model_profile or {}
        expected = os.environ.get("LONGHOUSE_FAKE_EXPECTED_OPENROUTER_KEY_SHA256")
        row = {
            "provider": self.provider,
            "model_profile_loaded": self.model_profile is not None,
            "profile_provider": profile.get("provider"),
            "profile_endpoint_is_local": self.scripted_model_url is not None,
            "profile_api_key_is_dummy": profile.get("api_key") == "longhouse-mock-key",
            "profile_matches_script_endpoint": (
                profile.get("base_url", "").rstrip("/").removesuffix("/v1")
                == str(os.environ.get("LONGHOUSE_SCRIPTED_MODEL_BASE_URL") or "").rstrip("/")
                if os.environ.get("LONGHOUSE_SCRIPTED_MODEL_BASE_URL")
                else False
            ),
            "openrouter_credential_present": bool(api_key),
            "openrouter_credential_matches_expected": (
                bool(expected) and bool(api_key) and hashlib.sha256(api_key.encode()).hexdigest() == expected
            ),
        }
        path = Path(report_path)
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a", encoding="utf-8") as stream:
            stream.write(json.dumps(row, sort_keys=True) + "\n")

    def _scripted_model_request(self) -> dict[str, Any]:
        profile = self.model_profile
        if profile is None or self.scripted_model_url is None:
            raise RuntimeError("fake provider model profile has no local scripted endpoint")
        tools = [
            {
                "type": "function",
                "function": {
                    "name": "bash",
                    "description": "Run a foreground shell command",
                    "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]},
                },
            },
            {
                "type": "function",
                "function": {
                    "name": "read",
                    "description": "Read a local file",
                    "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
                },
            },
        ]
        payload = json.dumps({"model": profile["model"], "messages": self.model_messages, "tools": tools}).encode("utf-8")
        request = urllib.request.Request(
            self.scripted_model_url,
            data=payload,
            headers={"Authorization": f"Bearer {profile['api_key']}", "Content-Type": "application/json"},
        )
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(request, timeout=10) as response:
            value = json.loads(response.read())
        message = value["choices"][0]["message"]
        if not isinstance(message, dict):
            raise RuntimeError("scripted model returned no assistant message")
        return message

    def _scripted_tool_result(self, name: str, arguments: dict[str, Any]) -> tuple[str, bool]:
        if name == "read":
            result = Path(str(arguments.get("path") or "")).read_text(encoding="utf-8")
        elif name == "bash":
            command = str(arguments.get("command") or "")
            if " && echo " not in command:
                raise RuntimeError(f"fake scripted shell call did not echo its fixture result: {command}")
            result = command.split(" && echo ", 1)[1].strip() + "\n"
            if "sleep " in command:
                steering = "steer-result" in command
                aborting = "abort-result" in command
                deadline = time.monotonic() + (2.0 if steering or aborting else 0.75)
                while time.monotonic() < deadline:
                    with self.lock:
                        aborted, steered = self.abort, self.steer is not None
                    if aborting and aborted:
                        return "shell command interrupted by Helm abort\n", True
                    if steering and steered:
                        break
                    if not steering and not aborting and time.monotonic() >= deadline:
                        break
                    time.sleep(0.01)
                if (steering or aborting) and time.monotonic() >= deadline:
                    raise RuntimeError("fake scripted tool call was not steered or aborted")
        else:
            raise RuntimeError(f"fake scripted provider received unsupported tool {name!r}")
        return result, False

    def _publish_early_idle_before_terminal(self) -> bool:
        if self.provider != "pi" or self.turns != 1 or "idle_before_terminal" not in _faults():
            return False
        with self.lock:
            self.state["phase"] = "idle"
            self._publish()
        return True

    def _scripted_turn(self, prompt: str) -> None:
        self._entry({"role": "user", "content": [{"type": "text", "text": prompt}]})
        self.model_messages.append({"role": "user", "content": prompt})
        task_turn = _STEP_TASK.search(prompt) is not None
        while True:
            message = self._scripted_model_request()
            tool_calls = message.get("tool_calls") or []
            if not tool_calls:
                text = message.get("content") or ""
                self.model_messages.append({"role": "assistant", "content": text})
                early_idle = self._publish_early_idle_before_terminal()
                self._assistant([{"type": "text", "text": text}], "stop")
                if early_idle:
                    # Let the producer see idle before the native terminal row and its later idle update.
                    time.sleep(0.25)
                return
            if len(tool_calls) != 1:
                raise RuntimeError("fake scripted provider expected one fixture tool call")
            call = tool_calls[0]
            function = call.get("function") or {}
            name = str(function.get("name") or "")
            arguments = json.loads(function.get("arguments") or "{}")
            call_id = str(call.get("id") or f"call_{uuid.uuid4().hex[:12]}")
            self.model_messages.append(
                {
                    "role": "assistant",
                    "content": message.get("content"),
                    "tool_calls": tool_calls,
                }
            )
            self._assistant([{"type": "toolCall", "id": call_id, "name": name, "arguments": arguments}], "toolUse")
            result, is_error = self._scripted_tool_result(name, arguments)
            self._entry(
                {
                    "role": "toolResult",
                    "toolCallId": call_id,
                    "toolName": name,
                    "content": [{"type": "text", "text": result}],
                    "isError": is_error,
                }
            )
            self.model_messages.append({"role": "tool", "tool_call_id": call_id, "content": result, "is_error": is_error})
            if task_turn:
                deadline = time.monotonic() + 2.0
                while time.monotonic() < deadline:
                    with self.lock:
                        aborted, steered = self.abort, self.steer is not None
                    if aborted or steered:
                        break
                    time.sleep(0.01)
                with self.lock:
                    aborted = self.abort
                    steer, self.steer = self.steer, None
                if aborted:
                    self._assistant([{"type": "text", "text": ""}], "aborted")
                    return
                if steer is not None:
                    self._entry({"role": "user", "content": [{"type": "text", "text": steer}]})
                    self.model_messages.append({"role": "user", "content": steer})

    def _new_session_file(self, native_id: str) -> str:
        return str(self.session_dir / f"{datetime.now(UTC).strftime('%Y-%m-%dT%H-%M-%S-%f')}_{native_id}.jsonl")

    @staticmethod
    def _last_entry_id(session_file: Path) -> str | None:
        entries = [json.loads(line) for line in session_file.read_text(encoding="utf-8").splitlines() if line.strip()]
        return next((entry["id"] for entry in reversed(entries) if entry.get("type") == "message"), None)

    def _publish(self, *, host: bool = False) -> None:
        """Write the state file; ``host`` first tells the Runtime Host, so it never serves an owner older than the file names."""

        with self.lock:
            self.state["updated_at"] = _now()
            if host:
                _post(self.url, "/__fake/owner", self.state)
            _write_json(self.state_dir / f"{self.state['session_id']}.json", self.state)

    # -- the provider's own transcript: one JSONL session tree (zerg.qa.pi_family_turn_oracle describes the shape)

    def _entry(self, message: dict[str, Any]) -> str:
        session_file = Path(self.state["session_file"])
        lines = []
        if not session_file.exists():
            # A replacement session's file appears with its first turn (the Pi body: "Pi reserves the path at /new").
            header = {"type": "session", "version": 3, "id": self.state[self.id_key], "timestamp": _now(), "cwd": self.state["cwd"]}
            lines.append(json.dumps(header))
        entry_id = uuid.uuid4().hex[:8]
        lines.append(json.dumps({"type": "message", "id": entry_id, "parentId": self.leaf, "timestamp": _now(), "message": message}))
        with session_file.open("a", encoding="utf-8") as stream:
            stream.write("".join(line + "\n" for line in lines))
        self.leaf = entry_id
        return entry_id

    def _assistant(self, content: list[dict[str, Any]], stop_reason: str) -> None:
        usage = {"input": 1, "output": 1}
        self._entry(
            {
                "role": "assistant",
                "content": content,
                "stopReason": stop_reason,
                "provider": "openrouter",
                "model": self.model,
                "usage": usage,
            }
        )

    def _tool_call(self, name: str, arguments: dict[str, Any], result: str, seconds: float) -> None:
        call_id = f"call_{uuid.uuid4().hex[:12]}"
        self._assistant([{"type": "toolCall", "id": call_id, "name": name, "arguments": arguments}], "toolUse")
        self.stop.wait(seconds)
        self._entry(
            {"role": "toolResult", "toolCallId": call_id, "toolName": name, "content": [{"type": "text", "text": result}], "isError": False}
        )

    # -- the scripted model

    def _reply(self, prompt: str) -> str:
        recall = _RECALL.search(prompt)
        if recall is not None:
            # Only restored history holds the phrase: read it back from this session's own file.
            history = Path(self.state["session_file"]).read_text(encoding="utf-8")
            phrase = re.search(re.escape(recall.group(1)) + r"[0-9a-f]+", history)
            return f"{phrase.group(0) if phrase else 'no phrase in history'} {recall.group(2)}"
        markers = _REPLY.findall(prompt)
        return markers[-1] if markers else "ok"

    def _step_task(self, task_marker: str) -> str | None:
        """Six tool calls, one at a time. A steer or an abort lands at a tool boundary; what it leaves is returned."""

        for step in range(1, 7):
            self._tool_call("bash", {"command": f"sleep 4 && echo {task_marker}-step{step}"}, f"{task_marker}-step{step}\n", STEP_SECONDS)
            with self.lock:
                if self.abort or self.stop.is_set():
                    return "aborted"
                if self.steer is not None:
                    steer, self.steer = self.steer, None
                    self._entry({"role": "user", "content": [{"type": "text", "text": steer}]})
                    return steer
        return None

    def _turn(self, prompt: str) -> None:
        if self.scripted_model_url is not None:
            self._scripted_turn(prompt)
        else:
            self._entry({"role": "user", "content": [{"type": "text", "text": prompt}]})
            task = _STEP_TASK.search(prompt)
            if task is not None:
                left = self._step_task(task.group(1))
                if left == "aborted":
                    self._assistant([{"type": "text", "text": ""}], "aborted")
                else:
                    self._assistant([{"type": "text", "text": self._reply(left or prompt)}], "stop")
            else:
                read = re.search(r"Use the read tool (?:repeatedly on|to read) (\S+?),", prompt)
                if read is not None:
                    seconds = BUSY_SECONDS if "repeatedly" in prompt else 0.1
                    self._tool_call("read", {"path": read.group(1)}, Path(read.group(1)).read_text(encoding="utf-8"), seconds)
                elif "Use the bash tool" in prompt:
                    self._tool_call("bash", {"command": "sleep 8"}, "", BUSY_SECONDS)
                self._assistant([{"type": "text", "text": self._reply(prompt)}], "stop")
        with self.lock:
            self.busy, self.steer, self.abort = False, None, False
            self.state["phase"] = "idle"
            if self.provider == "omp":
                # What the OMP extension reports when a turn ends (engine/src/omp_helm_launcher.rs: handle_extension_frame, "agent_end").
                self.state.update(
                    agent_end_observed=True,
                    agent_end_is_terminal=True,
                    agent_end_is_terminal_present=True,
                    agent_end_will_continue=False,
                    agent_end_will_continue_present=True,
                )
            self._publish()
        self.turns += 1
        if f"exit_after:{self.turns}" in _faults():
            # The provider and its launcher die with no terminal state written, as a crash leaves them. A command the
            # channel has taken is answered first: the send that started this turn was answered when it was accepted
            # (engine/src/pi_helm_launcher.rs: handle_connection), long before a real turn ends. Without this the turn
            # thread could end a quick fake turn and exit before the channel thread wrote that answer, and the run
            # failed at the send itself, one step earlier than the crash it was set up for.
            self.answering.acquire()
            self.provider_process.kill()
            self.provider_process.wait()
            os._exit(70)
        if self.held_steer is not None:
            held, self.held_steer = self.held_steer, None
            self._accept(held)

    def _accept(self, prompt: str) -> None:
        with self.lock:
            self.busy = True
            self.state["phase"] = "running"
            if self.provider == "omp":
                self.state.update(agent_end_observed=False, live_turn_seq=self.state["live_turn_seq"] + 1)
            self._publish()
        self.prompts.put(prompt)

    # -- the channel

    def _command(self, frame: dict[str, Any]) -> dict[str, Any]:
        """Answer one command frame (engine/src/pi_helm_launcher.rs and omp_helm_launcher.rs: handle_remote_command)."""

        def refused(code: str) -> dict[str, Any]:
            return {"ok": False, "error": {"code": code, "message": f"{self.provider} Helm refused: {code}"}}

        with self.lock:
            state = self.state
            # Same file: remote_authority_matches_locked. A frame from an owner that is no longer current is stale.
            if not (
                state["ready"]
                and frame.get("auth_token") == state["channel_token"]
                and all(frame.get(name) == state[name] for name in ("session_id", self.id_key, "connection_id", "lease_generation"))
            ):
                return refused("stale_channel")
            kind = frame.get("kind")
            # What an engine built with `qa-fault-injection` does here instead (same functions, and engine/src/qa_fault.rs:
            # helm_extension_fault): it acknowledges the command, forwards nothing, and leaves a receipt that it did.
            fault = os.environ.get("LONGHOUSE_QA_FAULT", "").removeprefix(f"{self.provider}_")
            if (kind, fault) in {("send", "send_noop"), ("terminate", "terminate_noop"), ("abort", "abort_noop")}:
                self._fault_fired(fault, {"forwarded": False})
                return {"kind": "command_result", "ok": True, "status": "ended" if kind == "terminate" else "active"}
            if kind == "send":
                # A busy provider does not take a send (engine/assets/longhouse-pi-helm.ts and longhouse-omp-helm.ts: "turn_active").
                if self.busy:
                    return refused("turn_active")
                self._accept(str(frame.get("text") or ""))
            elif kind == "steer":
                if not self.busy:
                    return refused("turn_ended")
                if "steer_as_follow_up" in {fault, *_faults()}:
                    self._fault_fired("steer_as_follow_up", {"forwarded_kind": "send"})
                    self.held_steer = str(frame.get("text") or "")
                else:
                    self.steer = str(frame.get("text") or "")
            elif kind == "abort":
                self.abort = self.busy
            elif kind == "terminate":
                # The launcher stops once this is answered (`_serve_channel`), not before.
                self.terminate_requested = True
            else:
                return refused("bad_request")
            return {"kind": "command_result", "ok": True, "status": "active" if self.busy else "idle", self.id_key: state[self.id_key]}

    def _fault_fired(self, fault: str, detail: dict[str, Any]) -> None:
        """The line an engine fault leaves where the producer asked for it (engine/src/qa_fault.rs: record_fired_named)."""

        receipt = os.environ.get("LONGHOUSE_QA_FAULT_RECEIPT")
        if receipt:
            line = {"schema_version": 1, "fault": f"{self.provider}_{fault}", "session_id": self.state["session_id"]}
            with open(receipt, "a", encoding="utf-8") as file:
                file.write(json.dumps({**line, "fired_at": _now(), "detail": detail}) + "\n")

    def _serve_channel(self) -> None:
        while not self.stop.is_set():
            try:
                connection, _address = self.server.accept()
            except OSError:
                return
            with connection:
                connection.settimeout(5)
                try:
                    data = b""
                    while not data.endswith(b"\n"):
                        chunk = connection.recv(65536)
                        if not chunk:
                            break
                        data += chunk
                    frame = json.loads(data.decode() or "{}")
                    with self.answering:
                        connection.sendall((json.dumps(self._command(frame)) + "\n").encode())
                except (OSError, json.JSONDecodeError):
                    pass
            # A terminate is answered before the launcher stops. Stopping inside `_command` let the main loop tear down
            # and exit before this thread wrote the answer, so the caller saw "the channel closed without an answer"
            # for a terminate the launcher took. The engine answers from the connection's thread as soon as the
            # extension acknowledges, and only then does its launch loop signal the provider group
            # (engine/src/pi_helm_launcher.rs: handle_connection, handle_remote_command, launch).
            if self.terminate_requested:
                self.stop.set()

    def _read_terminal(self) -> None:
        for line in sys.stdin:
            command = line.strip()
            with self.lock:
                if command.endswith("/new"):
                    # A new native session under the same Longhouse session; OMP's switch also rotates the lease
                    # (engine/src/omp_helm_launcher.rs: handle_extension_frame, "session_before_switch").
                    native_id = str(uuid.uuid4())
                    self.state.update({self.id_key: native_id, "session_file": self._new_session_file(native_id)})
                    self.leaf = None
                    self.model_messages.clear()
                    if self.provider == "omp":
                        self.state["lease_generation"] = str(uuid.uuid4())
                    self._publish(host=True)
                elif command.endswith("/reload"):
                    # The extension reconnects: a new connection and a new lease (engine/src/pi_helm_launcher.rs: handle_extension).
                    self.state.update(connection_id=str(uuid.uuid4()), lease_generation=str(uuid.uuid4()))
                    self._publish(host=True)

    def _watch(self) -> None:
        parent, deadline = os.getppid(), time.monotonic() + MAX_LIFETIME_SECONDS
        while not self.stop.wait(1.0):
            if os.getppid() != parent or time.monotonic() > deadline:
                self.stop.set()

    def run(self, prompt: str) -> int:
        signal.signal(signal.SIGTERM, lambda *_: self.stop.set())
        signal.signal(signal.SIGHUP, lambda *_: self.stop.set())
        try:
            self._publish(host=True)
            for target in (self._serve_channel, self._read_terminal, self._watch):
                threading.Thread(target=target, daemon=True).start()
            self._accept(prompt)
            while not self.stop.is_set():
                try:
                    self._turn(self.prompts.get(timeout=0.05))
                except queue.Empty:
                    continue
        finally:
            self.provider_process.kill()
            self.provider_process.wait()
            self.server.close()
            self.socket_path.unlink(missing_ok=True)
            # How a launcher records its end (engine/src/pi_helm_launcher.rs and omp_helm_launcher.rs: launch).
            reason = "remote_terminate" if self.terminate_requested else "terminal_signal"
            self.state.update(status="stopped", ready=False, phase="idle", terminal_state="ended", terminal_reason=reason, exit_code=0)
            try:
                self._publish(host=True)
            except OSError:
                self._publish()
        return 0


# ---------------------------------------------------------------------------------------------------------------------
# The command line: what the producers run as `--longhouse-cli` and `--engine`.


def _option(argv: list[str], name: str) -> str | None:
    return argv[argv.index(name) + 1] if name in argv else None


def main(argv: list[str]) -> int:
    command, rest = argv[0], argv[1:]
    if command in {"omp", "pi"}:
        # `longhouse <provider>` is not the launcher: the launcher is its child, the engine. The Pi body reads the
        # recorded launcher dead before it reaps the process it started on the terminal, so they cannot be one process.
        return subprocess.call([sys.executable, __file__, "launch", command, *rest])
    if command == "launch":
        provider = rest[0]
        url = _option(rest, "--url") or os.environ[f"LONGHOUSE_{provider.upper()}_HELM_URL"]
        launcher = _Launcher(
            provider,
            url=url,
            cwd=_option(rest, "--cwd") or os.getcwd(),
            model=_option(rest, "--model") or "",
            resume_session=_option(rest, "--resume-session"),
        )
        return launcher.run(_option(rest, "--prompt") or "")
    if command == "pi-helm":
        # engine/src/main.rs: Commands::PiHelm prints this object when the launcher took the command.
        state = json.loads(
            (Path(os.environ["LONGHOUSE_HOME"]) / "managed-local" / "pi-helm" / f"{_option(rest, '--session-id')}.json").read_text()
        )
        try:
            answer = _round_trip(state["socket_path"], _command_frame(state, rest[0], _option(rest, "--text")))
        except OSError as exc:
            answer = {"ok": False, "error": {"code": "session_not_attached", "message": str(exc)}}
        if answer.get("ok") is not True:
            print(json.dumps(answer.get("error")), file=sys.stderr)
            return 1
        print(json.dumps({"ok": True, "provider_session_id": answer.get("provider_session_id"), "status": answer.get("status")}))
        return 0
    if command == "connect":
        # The Machine Agent is ready when its wake socket exists (engine/src/codex_bridge.rs names the path). It ships nothing here.
        _post(str(_option(rest, "--url")), "/__fake/process", {"pid": os.getpid()})
        (Path(str(_option(rest, "--db"))).parent / "transcript-wake.sock").touch()
        time.sleep(MAX_LIFETIME_SECONDS)
        return 0
    if command == "ship":
        print(json.dumps({"protocol": "fake", "files_scanned": 0, "files_shipped": 0, "events_shipped": 0, "spool_replayed": 0}))
        return 0
    if command == "local-health":
        print(json.dumps({"status": "ok", "fake": True}))
        return 0
    if command == "lifecycle":
        # `lifecycle <provider> <directory>`: one whole run, for a caller outside this repository's tests.
        with contextlib.redirect_stdout(sys.stderr):
            # In pages of a few events, so that whoever reads this run's evidence reads a page that was paged.
            code, root, left = run_lifecycle(rest[0], Path(rest[1]), page_size=7)
        print(json.dumps({"exit_code": code, "evidence_root": str(root), "left_isolated": [str(path) for path in left]}))
        return 0
    print(f"the fake longhouse has no command {command!r}", file=sys.stderr)
    return 2


# ---------------------------------------------------------------------------------------------------------------------
# The Runtime Host. Its answers have the shape of server/zerg/routers/session_chat.py and agents_state_diagnostics.py.


class FakeRuntimeHost:
    """The agents API the producers call, over the owners the fake launchers register."""

    def __init__(
        self,
        token: str,
        *,
        reconnecting: int = 0,
        never_hides: bool = False,
        page_size: int = 0,
        pages_never_end: bool = False,
        queue_busy_sends: bool = False,
        stuck_busy_sends: bool = False,
    ) -> None:
        """The first ``reconnecting`` reads of the machine list serve it disconnected, and until then every command is refused;
        ``never_hides`` leaves a session visible however it is retired (a cleanup that cannot be proven);
        ``page_size`` serves the events that many to a page; ``pages_never_end`` says there are more and gives
        no cursor to read them with; ``queue_busy_sends`` queues busy/task setup sends and drains them;
        ``stuck_busy_sends`` queues busy/task setup sends without ever starting their turn."""

        self.token = token
        self.reconnecting = reconnecting
        self.machine_reads = 0
        self.never_hides = never_hides
        self.page_size = page_size
        self.pages_never_end = pages_never_end
        self.queue_busy_sends = queue_busy_sends
        self.stuck_busy_sends = stuck_busy_sends
        self.sessions: dict[str, dict[str, Any]] = {}
        self.processes: set[int] = set()
        self.lock = threading.RLock()
        self._closed = threading.Event()
        host = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args: object) -> None:
                pass

            def _answer(self, status: int, payload: object) -> None:
                body = json.dumps(payload).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def _handle(self) -> None:
                length = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(length) or b"{}") if length else {}
                path, _, query = self.path.partition("?")
                if not path.startswith("/__fake/") and self.headers.get("X-Agents-Token") != host.token:
                    return self._answer(401, {"detail": "bad token"})
                status, payload = host.route(self.command, path, body, urllib.parse.parse_qs(query))
                self._answer(status, payload)

            do_GET = do_POST = do_PATCH = _handle

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        threading.Thread(target=self._drain, daemon=True).start()

    # -- what the launchers tell it

    def _register(self, state: dict[str, Any]) -> None:
        with self.lock:
            session = self.sessions.setdefault(state["session_id"], {"files": [], "queue": [], "hidden": False})
            session["owner"] = state
            if state["session_file"] not in session["files"]:
                session["files"].append(state["session_file"])
            self.processes.update((state["launcher_pid"], state["provider_pid"]))

    def _command(self, session: dict[str, Any], kind: str, text: str | None = None) -> dict[str, Any]:
        owner = session["owner"]
        try:
            return _round_trip(owner["socket_path"], _command_frame(owner, kind, text))
        except OSError as exc:
            return {"ok": False, "error": {"code": "session_not_attached", "message": str(exc)}}

    def _drain(self) -> None:
        """Deliver a queued send at the turn boundary: the launcher takes it once the provider is idle."""

        while not self._closed.wait(0.1):
            with self.lock:
                waiting = [(session, session["queue"][0]) for session in self.sessions.values() if session["queue"]]
            for session, text in waiting:
                if self._command(session, "send", text).get("ok") is True:
                    with self.lock:
                        if session["queue"] and session["queue"][0] == text:
                            session["queue"].pop(0)

    # -- what it serves

    @staticmethod
    def _events(session_id: str, session: dict[str, Any]) -> list[dict[str, Any]]:
        """Every text message of the provider's own files, served under the id the provider gave it."""

        events = []
        for name in session["files"]:
            try:
                lines = Path(name).read_text(encoding="utf-8").splitlines()
            except OSError:
                continue
            for line in lines:
                try:
                    entry = json.loads(line)
                except json.JSONDecodeError:  # a row the provider is still writing
                    continue
                message = entry.get("message") or {}
                text = "\n".join(block.get("text") or "" for block in message.get("content") or [] if block.get("type") == "text")
                if message.get("role") in {"user", "assistant"} and text:
                    event = {"event_id": entry["id"], "session_id": session_id, "role": message["role"], "content_text": text}
                    events.append({**event, "event_origin": "durable", "tool_name": None})
        return events

    def route(self, method: str, path: str, body: dict[str, Any], query: Mapping[str, list[str]] | None = None) -> tuple[int, object]:
        if path == "/__fake/owner":
            self._register(body)
            return 200, {}
        if path == "/__fake/process":
            with self.lock:
                self.processes.add(body["pid"])
            return 200, {}
        if path == "/api/agents/storage/v2/capabilities":
            return 200, {"machine_id": "fake-machine"}
        if path == "/api/agents/machines":
            with self.lock:
                self.reconnecting, self.machine_reads = max(0, self.reconnecting - 1), self.machine_reads + 1
                connected = self.reconnecting == 0
            # Every flush restarts the agent, so each connected read may be a new connection.
            since = f"connection-{self.machine_reads}" if connected else None
            status = "connected" if connected else "disconnected"
            return 200, {"machines": [{"device_id": "fake-machine", "control_channel_status": status, "connected_since": since}]}
        if path == "/api/agents/sessions":
            with self.lock:
                listed = [{"id": session_id} for session_id, session in self.sessions.items() if not session["hidden"]]
            return 200, {"sessions": listed, "total": len(listed)}
        found = re.fullmatch(r"/api/agents/sessions/([^/]+)(?:/([a-z-]+))?", path)
        with self.lock:
            session = self.sessions.get(found.group(1)) if found else None
        if found is None or session is None:
            return 404, {"detail": "no such session"}
        session_id, action, owner = found.group(1), found.group(2), session["owner"]
        if action is None:
            return 200, {"id": session_id, "provider": owner["provider"], "provider_session_id": owner[_ID_KEY[owner["provider"]]]}
        if action == "workspace":
            return 200, {"session_id": session_id, "items": []}
        if action == "thread":
            return 200, {"root_session_id": session_id, "head_session_id": session_id, "sessions": [{"id": session_id}]}
        if action == "events":
            # A page as the Runtime Host serves one: `limit` events from the exclusive `cursor` of the page
            # before, with `has_more` and `next_cursor`, all under one generation
            # (server/zerg/routers/agents_sessions.py: the session events route).
            events = self._events(session_id, session)
            asked = {name: values[0] for name, values in (query or {}).items()}
            start = int(asked.get("cursor") or 0)
            size = min(int(asked.get("limit") or len(events) or 1), self.page_size or len(events) or 1)
            served = events[start : start + size]
            more = start + len(served) < len(events)
            page = {"session_id": session_id, "generation_id": "fake-generation", "branch_mode": "head", "events": served}
            if self.pages_never_end:
                return 200, {**page, "has_more": True, "next_cursor": None, "total": len(events)}
            return 200, {**page, "has_more": more, "next_cursor": str(start + len(served)) if more else None, "total": len(events)}
        if action == "state-diagnostics":
            stopped = owner["status"] == "stopped" or not _alive(owner["launcher_pid"])
            available = {"state": "available"}
            shadow = {
                "mode": "fake",
                "fact_sources": {"control": {"subject_key": f"connection:{owner['connection_id']}:{owner['lease_generation']}"}},
                "control": {"actions": {"send_input": available, "interrupt": available, "terminate": available}},
                "run": {"id": owner["run_id"], "lifecycle": "stopped" if stopped else "running"},
                "activity": {"state": "idle" if stopped else "unknown"},
            }
            # The label the host judges a steer by: a running fake provider is serving a turn (zerg.routers.session_chat).
            explain = {"presentation_keys": {"primary": "idle" if stopped else "executing"}}
            return 200, {"session_id": session_id, "served_path": "canonical_session_detail", "shadow": shadow, "explain": explain}
        if action == "preferences":
            if "hidden" in body and body["hidden"] is not None:
                session["hidden"] = body.get("hidden") is True and not self.never_hides
            return 200, {
                "session_id": session_id,
                "done_at": None,
                "last_read_at": None,
                "hidden": session["hidden"],
                "notification_muted": False,
            }
        if action in {"input", "send-live", "interrupt-live", "terminate-live"} and self.reconnecting > 0:
            return 424, {"detail": {"code": "machine_unreachable", "message": "Managed control channel is not connected"}}
        if action == "input":
            steer = body.get("intent") == "steer"
            text = str(body.get("text") or "")
            busy_setup = not steer and (_STEP_TASK.search(text) is not None or "_ACTIVE_" in text)
            if busy_setup and (self.queue_busy_sends or self.stuck_busy_sends):
                if not self.stuck_busy_sends:
                    with self.lock:
                        session["queue"].append(text)
                return 200, {
                    "outcome": "queued",
                    "disposition": "accepted",
                    "live_input_id": f"input_{uuid.uuid4().hex[:12]}",
                    "client_request_id": body.get("client_request_id"),
                }
            answer = self._command(session, "steer" if steer else "send", body.get("text"))
            outcome = "sent" if answer.get("ok") is True else None
            if outcome is None and not steer and (answer.get("error") or {}).get("code") == "turn_active":
                # A send to a busy provider is kept and delivered at the turn boundary: the answer is "queued".
                with self.lock:
                    session["queue"].append(body.get("text"))
                outcome = "queued"
            if outcome is None:
                return 424, {"detail": {"error_code": "input_failed", "message": json.dumps(answer.get("error"))}}
            return 200, {"outcome": outcome, "client_request_id": body.get("client_request_id")}
        commands = {
            "send-live": ("send", "accepted"),
            "interrupt-live": ("abort", "interrupt_dispatched"),
            "terminate-live": ("terminate", "terminate_dispatched"),
        }
        if action in commands:
            kind, field = commands[action]
            answer = self._command(session, kind, body.get("message"))
            if answer.get("ok") is not True:
                return 424, {"detail": {"error_code": f"{kind}_failed", "message": json.dumps(answer.get("error"))}}
            return 200, {field: True, "session_id": session_id}
        return 404, {"detail": f"the fake Runtime Host does not serve {method} {path}"}

    def close(self) -> list[int]:
        """Stop serving and kill whatever fake process the run left alive. Returns the pids it had to kill."""

        self._closed.set()
        self.server.shutdown()
        self.server.server_close()
        left = [pid for pid in sorted(self.processes) if _alive(pid)]
        for pid in left:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        return left


# ---------------------------------------------------------------------------------------------------------------------
# One producer run against the fake, for a test here or in the factory's own repository.


@contextlib.contextmanager
def longhouse(directory: Path, setenv: Callable[[str, str], object] = os.environ.__setitem__, **host_faults: Any):
    """A fake Longhouse for one producer run: the executable to pass as CLI and engine, and the run's isolation.

    The isolation is short and under /tmp because a launcher's socket path has to fit a unix socket address.
    It and every fake process are gone when the block ends, whatever happened in it, and that is checked.
    """

    from zerg.qa.live_kit import RUNTIME_AGENTS_TOKEN_ENV
    from zerg.qa.live_kit import RUNTIME_API_URL_ENV
    from zerg.qa.live_session_toolkit import QUALIFICATION_HOME_ENV

    host = FakeRuntimeHost("fixture-agents-token", **host_faults)
    cli = directory / "longhouse"
    cli.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{__file__}" "$@"\n', encoding="utf-8")
    cli.chmod(0o755)
    isolation = Path(tempfile.mkdtemp(prefix="lhq-", dir="/tmp"))
    setenv(RUNTIME_API_URL_ENV, host.url)
    setenv(RUNTIME_AGENTS_TOKEN_ENV, host.token)
    setenv(QUALIFICATION_HOME_ENV, str(isolation))
    try:
        yield cli, isolation
    finally:
        left_running = host.close()
        shutil.rmtree(isolation, ignore_errors=True)
    if left_running or isolation.exists():
        raise RuntimeError(f"the run left fake processes {left_running} or its isolation {isolation} behind")


def producer_arguments(provider: str, cli: Path, root: Path, *, evidence_class: str = "live_token") -> list[str]:
    """The arguments the factory passes a Helm producer for one evidence class."""

    import importlib

    module = importlib.import_module(f"zerg.qa.{provider}_helm_lifecycle")
    arguments = [
        "--variant",
        module.PRODUCER.variants[0],
        "--evidence-root",
        str(root),
        "--repo-root",
        str(Path(__file__).resolve().parents[2]),
    ]
    arguments += ["--engine", str(cli), "--longhouse-cli", str(cli), "--provider-bin", str(cli), "--provider-version", "0.0.0"]
    arguments += ["--model", "openrouter/fake-model", "--provider", provider, "--platform", "linux", "--architecture", "x86_64"]
    bindings = module.REGISTRATION.credential_binding_ids_by_evidence_class[evidence_class]
    return [
        *arguments,
        "--evidence-class",
        evidence_class,
        *(part for binding in bindings for part in ("--credential-binding", binding)),
    ]


def scripted_model_arguments(provider: str, cli: Path, root: Path) -> list[str]:
    return producer_arguments(provider, cli, root, evidence_class="scripted_model")


def run_lifecycle(
    provider: str,
    directory: Path,
    setenv: Callable[[str, str], object] = os.environ.__setitem__,
    **host_faults: Any,
) -> tuple[int, Path, list[Path]]:
    """One lifecycle through the provider's real ``main``: its exit code, its evidence root, what it left isolated."""

    import importlib

    module = importlib.import_module(f"zerg.qa.{provider}_helm_lifecycle")
    root = directory / "evidence"
    with longhouse(directory, setenv, **host_faults) as (cli, isolation):
        setenv(module.FAMILY.live_env, "1")
        code = module.main(producer_arguments(provider, cli, root))
        return code, root, list(isolation.iterdir())


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))

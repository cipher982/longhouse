"""Server code never answers 502 or 504.

Cloudflare replaces any origin 502 or 504 with its own HTML page, so a typed
JSON body sent with either status never reaches the browser, the CLI or the
phone; they see an edge error and guess. A definite failure answers 424 (or
another truthful 4xx) and an unknown outcome or unavailable upstream answers
503; both pass the edge with their body intact.

This scans the code that builds HTTP responses for the two statuses written as
a starlette/http constant, as ``status_code=502|504``, or as the first argument
to an exception or response constructor. A status relayed from an upstream
variable is not visible here; the route tests cover those.
"""

from __future__ import annotations

import ast
from pathlib import Path

_ZERG = Path(__file__).resolve().parents[1] / "zerg"
_SCANNED = [
    _ZERG / "main.py",
    _ZERG / "routers",
    _ZERG / "services",
    _ZERG / "middleware",
    _ZERG / "dependencies",
    _ZERG / "auth",
]
_EDGE_REPLACED = {502, 504}
_EDGE_REPLACED_NAMES = {"HTTP_502_BAD_GATEWAY", "HTTP_504_GATEWAY_TIMEOUT", "BAD_GATEWAY", "GATEWAY_TIMEOUT"}


def _python_files() -> list[Path]:
    files: list[Path] = []
    for root in _SCANNED:
        if root.is_file():
            files.append(root)
        elif root.is_dir():
            files.extend(sorted(root.rglob("*.py")))
    return files


def _is_edge_status(node: ast.AST | None) -> bool:
    return isinstance(node, ast.Constant) and type(node.value) is int and node.value in _EDGE_REPLACED


def _callee_name(func: ast.AST) -> str:
    if isinstance(func, ast.Name):
        return func.id
    if isinstance(func, ast.Attribute):
        return func.attr
    return ""


def edge_replaced_statuses(source: str, filename: str = "<string>") -> list[str]:
    findings: list[str] = []
    for node in ast.walk(ast.parse(source, filename=filename)):
        if isinstance(node, ast.Attribute) and node.attr in _EDGE_REPLACED_NAMES:
            findings.append(f"{filename}:{node.lineno} {node.attr}")
        elif isinstance(node, ast.keyword) and node.arg in {"status_code", "status"} and _is_edge_status(node.value):
            findings.append(f"{filename}:{node.value.lineno} {node.arg}={node.value.value}")
        elif isinstance(node, ast.Call) and node.args and _is_edge_status(node.args[0]):
            name = _callee_name(node.func)
            if name.endswith(("Exception", "Error", "Response")):
                findings.append(f"{filename}:{node.lineno} {name}({node.args[0].value}, ...)")
    return findings


def test_the_scan_sees_every_form_it_claims_to():
    source = "\n".join(
        [
            "raise HTTPException(status_code=status.HTTP_502_BAD_GATEWAY, detail='x')",
            "raise HTTPException(status_code=504, detail='x')",
            "raise TitleRelayError(502, 'code')",
            "return JSONResponse(504, content={})",
            "x = HTTPStatus.GATEWAY_TIMEOUT",
            # Not responses: a retry set and an unrelated call stay legal.
            "RETRYABLE = frozenset({429, 502, 503, 504})",
            "limit(502)",
        ]
    )
    assert len(edge_replaced_statuses(source)) == 5


def test_server_code_never_answers_502_or_504():
    findings: list[str] = []
    for path in _python_files():
        findings.extend(edge_replaced_statuses(path.read_text(encoding="utf-8"), str(path.relative_to(_ZERG.parent))))
    assert not findings, (
        "Cloudflare replaces an origin 502 or 504 with HTML. Answer 424 for a definite failure "
        "or 503 for an unknown outcome or unavailable upstream:\n" + "\n".join(findings)
    )

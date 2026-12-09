#!/usr/bin/env python3
"""Deterministic AST ratchets for Longhouse backend boundaries.

Enforces invariants previously documented only in prose (`.agents/skills/zerg-backend/SKILL.md`):

  1. layer-import        Layer import boundaries under `server/zerg/`:
                         - `models/` must never import `zerg.services` or `zerg.routers`
                         - `catalogd/` and `searchd/` must never import `zerg.routers`
                         - `services/` must not add new imports of `zerg.routers` (shrink-only allowlist)
  2. router-db-commit    No new `.commit()` calls in `server/zerg/routers/` (shrink-only allowlist)
  3. legacy-runtime-state
                         No new references to legacy `session_runtime_state` / `SessionRuntimeState`
                         in `server/zerg/` (shrink-only allowlist)
  4. root-api-route      Every `/api/*` route lives on `api_app`, not root `app`
                         (only `app.mount("/api", api_app)` may bind `/api` on root `app`)
  5. agents-base         Agent infrastructure ORM models (`models/agents.py`, `models/agents_*.py`,
                         and any `models/*.py` importing `AgentsBase`) inherit from `AgentsBase`,
                         not `Base`.

Existing grandfathered entries live in `scripts/ci/backend-boundaries.allow` with a reason.
The allowlist is a shrink-only ratchet:
  - a new violation fails;
  - a listed entry whose violation is gone fails (delete the line in the same commit);
  - with `--base REV`, any entry not present in `REV` fails;
  - zero-violation rules (`root-api-route`, `agents-base`, and `models/`|`catalogd/`|`searchd/`
    layer imports) cannot be allowlisted.

Usage:
  check_backend_boundaries.py [check] [--root DIR] [--rev REV] [--base REV]
"""

from __future__ import annotations

import argparse
import ast
import io
import subprocess
import sys
import tarfile
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Iterable
from typing import Mapping

REPO_ROOT = Path(__file__).resolve().parents[2]
ALLOWLIST = "scripts/ci/backend-boundaries.allow"
SOURCE_PREFIX = "server/zerg/"

RULE_LAYER_IMPORT = "layer-import"
RULE_ROUTER_DB_COMMIT = "router-db-commit"
RULE_LEGACY_RUNTIME_STATE = "legacy-runtime-state"
RULE_ROOT_API_ROUTE = "root-api-route"
RULE_AGENTS_BASE = "agents-base"

ALLOWLISTABLE_RULES = frozenset({RULE_LAYER_IMPORT, RULE_ROUTER_DB_COMMIT, RULE_LEGACY_RUNTIME_STATE})

LEGACY_RUNTIME_TOKENS = ("session_runtime_state", "SessionRuntimeState")

ROUTE_METHODS = frozenset(
    {
        "get",
        "post",
        "put",
        "delete",
        "patch",
        "options",
        "head",
        "trace",
        "api_route",
        "websocket",
        "add_api_route",
        "add_api_websocket_route",
    }
)

AllowKey = tuple[str, str]


@dataclass(frozen=True)
class Finding:
    rule: str
    key: str
    detail: str
    allowlistable: bool = True

    @property
    def allow_key(self) -> AllowKey:
        return (self.rule, self.key)


# --- file loading ----------------------------------------------------------


def _ignorable(path: str) -> bool:
    parts = path.split("/")
    return path.endswith(".pyc") or any(part == "__pycache__" or part.startswith(".") for part in parts)


def read_sources(root: Path) -> dict[str, str]:
    """Every Python file under `server/zerg/`."""
    zerg_dir = root / "server" / "zerg"
    if not zerg_dir.is_dir():
        return {}
    paths = [path.relative_to(root).as_posix() for path in zerg_dir.rglob("*.py") if not _ignorable(path.relative_to(root).as_posix())]
    return {path: (root / path).read_text(encoding="utf-8") for path in sorted(paths)}


def _module_of(path: str) -> str | None:
    if not (path.startswith(SOURCE_PREFIX) and path.endswith(".py")):
        return None
    module = path[len("server/") : -len(".py")].replace("/", ".")
    return module.removesuffix(".__init__")


def _docstring_ids(tree: ast.AST) -> set[int]:
    ids: set[int] = set()
    for node in ast.walk(tree):
        if isinstance(node, (ast.Module, ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            body = node.body
            if body and isinstance(body[0], ast.Expr) and isinstance(body[0].value, ast.Constant):
                ids.add(id(body[0].value))
    return ids


def _is_dynamic_import(func: ast.expr, loaders: set[str | None]) -> bool:
    if isinstance(func, ast.Name):
        return func.id in loaders
    return isinstance(func, ast.Attribute) and func.attr in ("import_module", "__import__")


# --- Rule 1: layer-import --------------------------------------------------


def _layer_rule(importer: str, imported: str) -> tuple[bool, bool] | None:
    """Return `(forbidden, allowlistable)` or None when the import does not cross a restricted layer."""
    if importer.startswith("server/zerg/models/"):
        if imported.startswith(("server/zerg/services/", "server/zerg/routers/")):
            return (True, False)
    elif importer.startswith(("server/zerg/catalogd/", "server/zerg/searchd/")):
        if imported.startswith("server/zerg/routers/"):
            return (True, False)
    elif importer.startswith("server/zerg/services/"):
        if imported.startswith("server/zerg/routers/"):
            return (True, True)
    return None


def _is_layer_import_allowlistable(key: str) -> bool:
    importer, sep, imported = (part.strip() for part in key.partition("->"))
    if not (sep and importer and imported and "->" not in imported):
        return False
    rule = _layer_rule(importer, imported)
    return bool(rule and rule[1])


def check_layer_imports(
    sources: Mapping[str, str],
    trees: dict[str, ast.AST],
    modules: Mapping[str, str],
) -> list[Finding]:
    def resolve(dotted: str) -> str | None:
        parts = dotted.split(".")
        min_parts = 2 if dotted in ("zerg.services", "zerg.routers") or dotted.startswith(("zerg.services.", "zerg.routers.")) else 1
        while len(parts) >= min_parts:
            if (path := modules.get(".".join(parts))) is not None:
                return path
            parts.pop()
        if dotted == "zerg.services":
            return "server/zerg/services/__init__.py"
        if dotted.startswith("zerg.services."):
            return "server/" + dotted.replace(".", "/") + ".py"
        if dotted == "zerg.routers":
            return "server/zerg/routers/__init__.py"
        if dotted.startswith("zerg.routers."):
            return "server/" + dotted.replace(".", "/") + ".py"
        return None

    findings: dict[AllowKey, Finding] = {}
    for importer, source in sources.items():
        if importer.startswith("server/zerg/models/"):
            if "services" not in source and "routers" not in source:
                continue
        elif importer.startswith(("server/zerg/catalogd/", "server/zerg/searchd/", "server/zerg/services/")):
            if "routers" not in source:
                continue
        else:
            continue

        tree = trees.setdefault(importer, ast.parse(source, filename=importer))
        own = _module_of(importer)
        package = own.split(".") if own and importer.endswith("/__init__.py") else (own or "").split(".")[:-1]
        loaders: set[str | None] = {"import_module", "__import__"} | {
            alias.asname
            for node in ast.walk(tree)
            if isinstance(node, ast.ImportFrom) and node.module == "importlib"
            for alias in node.names
            if alias.name == "import_module" and alias.asname
        }

        def record(dotted: str, lineno: int) -> None:
            if not (dotted == "zerg" or dotted.startswith("zerg.")):
                return
            imported = resolve(dotted)
            if not imported or imported == importer:
                return
            rule = _layer_rule(importer, imported)
            if rule is None:
                return
            _, allowlistable = rule
            key = f"{importer} -> {imported}"
            detail = f"{importer}:{lineno} imports {imported} (forbidden layer dependency)"
            findings.setdefault((RULE_LAYER_IMPORT, key), Finding(RULE_LAYER_IMPORT, key, detail, allowlistable))

        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                for alias in node.names:
                    record(alias.name, node.lineno)
            elif isinstance(node, ast.ImportFrom):
                if node.level:
                    keep = len(package) - (node.level - 1)
                    if keep <= 0:
                        continue
                    base = ".".join([*package[:keep], *(node.module.split(".") if node.module else [])])
                else:
                    base = node.module or ""
                if not (base == "zerg" or base.startswith("zerg.")):
                    continue
                submodules = [
                    a.name
                    for a in node.names
                    if a.name != "*"
                    and (
                        f"{base}.{a.name}" in modules
                        or f"{base}.{a.name}" in ("zerg.services", "zerg.routers")
                        or f"{base}.{a.name}".startswith(("zerg.services.", "zerg.routers."))
                    )
                ]
                if len(submodules) < len(node.names):
                    record(base, node.lineno)
                for name in submodules:
                    record(f"{base}.{name}", node.lineno)
            elif isinstance(node, ast.Call) and _is_dynamic_import(node.func, loaders):
                if node.args and isinstance(node.args[0], ast.Constant) and isinstance(node.args[0].value, str):
                    record(node.args[0].value, node.lineno)

    return sorted(findings.values(), key=lambda f: f.key)


# --- Rule 2: router-db-commit ----------------------------------------------


def _walk_with_symbols(tree: ast.Module) -> Iterable[tuple[str, ast.AST]]:
    """Yield `(enclosing_symbol, node)` for every AST node in a module.

    Top-level `Assign`/`AnnAssign` with a single `ast.Name` target uses that variable name;
    functions/methods/classes use dotted names (`Outer.inner`); other top-level statements
    use `<module>`.
    """

    def visit(node: ast.AST, scope: tuple[str, ...]) -> Iterable[tuple[str, ast.AST]]:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            inner = (*scope, node.name)
            sym = ".".join(inner)
            yield (sym, node)
            for child in ast.iter_child_nodes(node):
                yield from visit(child, inner)
            return

        if not scope:
            target_name: str | None = None
            if isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name):
                target_name = node.targets[0].id
            elif isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
                target_name = node.target.id
            if target_name:
                inner = (target_name,)
                yield (target_name, node)
                for child in ast.iter_child_nodes(node):
                    yield from visit(child, inner)
                return

        sym = ".".join(scope) if scope else "<module>"
        yield (sym, node)
        for child in ast.iter_child_nodes(node):
            yield from visit(child, scope)

    for stmt in tree.body:
        yield from visit(stmt, ())


def check_router_db_commits(sources: Mapping[str, str], trees: dict[str, ast.AST]) -> list[Finding]:
    findings: dict[AllowKey, Finding] = {}
    for path, source in sources.items():
        if not path.startswith("server/zerg/routers/"):
            continue
        if "commit" not in source:
            continue
        tree = trees.setdefault(path, ast.parse(source, filename=path))
        assert isinstance(tree, ast.Module)
        for symbol, node in _walk_with_symbols(tree):
            if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) and node.func.attr == "commit":
                key = f"{path}:{symbol}"
                detail = (
                    f"{path}:{node.lineno} calls `.commit()` inside `{symbol}`; "
                    "route writes through WriteSerializer or a service helper instead of committing in routers"
                )
                findings.setdefault((RULE_ROUTER_DB_COMMIT, key), Finding(RULE_ROUTER_DB_COMMIT, key, detail, True))
    return sorted(findings.values(), key=lambda f: f.key)


# --- Rule 3: legacy-runtime-state ------------------------------------------


def _contains_legacy_runtime_token(text: str) -> bool:
    return any(token in text for token in LEGACY_RUNTIME_TOKENS)


def check_legacy_runtime_state(sources: Mapping[str, str], trees: dict[str, ast.AST]) -> list[Finding]:
    findings: dict[AllowKey, Finding] = {}
    for path, source in sources.items():
        if not _contains_legacy_runtime_token(source):
            continue
        tree = trees.setdefault(path, ast.parse(source, filename=path))
        assert isinstance(tree, ast.Module)
        docstrings = _docstring_ids(tree)
        for symbol, node in _walk_with_symbols(tree):
            if id(node) in docstrings:
                continue
            matched = False
            if isinstance(node, ast.Name) and node.id in LEGACY_RUNTIME_TOKENS:
                matched = True
            elif isinstance(node, ast.Attribute) and node.attr in LEGACY_RUNTIME_TOKENS:
                matched = True
            elif isinstance(node, ast.Import):
                matched = any(_contains_legacy_runtime_token(a.name) for a in node.names)
            elif isinstance(node, ast.ImportFrom):
                matched = bool(
                    (node.module and _contains_legacy_runtime_token(node.module))
                    or any(_contains_legacy_runtime_token(a.name) for a in node.names)
                )
            elif isinstance(node, ast.Constant) and isinstance(node.value, str):
                matched = _contains_legacy_runtime_token(node.value)
            if matched:
                key = f"{path}:{symbol}"
                lineno = getattr(node, "lineno", 1)
                detail = (
                    f"{path}:{lineno} references legacy `session_runtime_state` inside `{symbol}`; "
                    "served session state authority comes from catalogd fact snapshots"
                )
                findings.setdefault(
                    (RULE_LEGACY_RUNTIME_STATE, key),
                    Finding(RULE_LEGACY_RUNTIME_STATE, key, detail, True),
                )
    return sorted(findings.values(), key=lambda f: f.key)


# --- Rule 4: root-api-route ------------------------------------------------


def _is_api_path(path: str) -> bool:
    return path == "/api" or path.startswith("/api/")


def _string_prefix(node: ast.AST) -> str | None:
    """Return the constant string (or leading literal prefix of an f-string / `+` concat)."""
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    if isinstance(node, ast.JoinedStr) and node.values:
        first = node.values[0]
        if isinstance(first, ast.Constant) and isinstance(first.value, str):
            return first.value
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        left = _string_prefix(node.left)
        right = _string_prefix(node.right)
        if left is not None and right is not None:
            return left + right
        return left
    return None


def _call_arg(call: ast.Call, pos: int, kw_name: str) -> ast.AST | None:
    if len(call.args) > pos:
        return call.args[pos]
    for kw in call.keywords:
        if kw.arg == kw_name:
            return kw.value
    return None


def _router_defines_api_path(
    router_path: str,
    router_symbol: str,
    sources: Mapping[str, str],
    trees: dict[str, ast.AST],
) -> list[tuple[int, str]]:
    """Inspect a router module for `/api` prefixes or routes on `router_symbol`."""
    source = sources.get(router_path)
    if source is None:
        return []
    tree = trees.setdefault(router_path, ast.parse(source, filename=router_path))
    hits: list[tuple[int, str]] = []
    for node in ast.walk(tree):
        # `router = APIRouter(prefix="/api/...")` or `router: APIRouter = APIRouter(prefix="/api/...")`
        if isinstance(node, (ast.Assign, ast.AnnAssign)):
            if isinstance(node, ast.Assign):
                targets = [t.id for t in node.targets if isinstance(t, ast.Name)]
            else:
                targets = [node.target.id] if isinstance(node.target, ast.Name) else []
            if router_symbol in targets and isinstance(node.value, ast.Call):
                prefix_node = None
                for kw in node.value.keywords:
                    if kw.arg == "prefix":
                        prefix_node = kw.value
                prefix = _string_prefix(prefix_node) if prefix_node is not None else None
                if prefix and _is_api_path(prefix):
                    hits.append((node.lineno, f"APIRouter(prefix={prefix!r})"))
        # `@router.get("/api/...")` or `router.add_api_route("/api/...", ...)`
        elif isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute):
            if isinstance(node.func.value, ast.Name) and node.func.value.id == router_symbol and node.func.attr in ROUTE_METHODS:
                arg = _call_arg(node, 0, "path")
                path = _string_prefix(arg) if arg is not None else None
                if path and _is_api_path(path):
                    hits.append((node.lineno, f"{router_symbol}.{node.func.attr}({path!r})"))
    return hits


def check_root_api_routes(
    sources: Mapping[str, str],
    trees: dict[str, ast.AST],
    modules: Mapping[str, str],
) -> list[Finding]:
    findings: list[Finding] = []

    def inspect_app_calls(path: str, app_names: set[str], api_app_names: set[str]) -> None:
        source = sources[path]
        tree = trees.setdefault(path, ast.parse(source, filename=path))

        # Map imported router alias -> (module_path, original_symbol) and module alias -> module_path
        imported_routers: dict[str, tuple[str, str]] = {}
        imported_modules: dict[str, str] = {}
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                for alias in node.names:
                    mod_path = modules.get(alias.name)
                    if mod_path and alias.asname:
                        imported_modules[alias.asname] = mod_path
            elif isinstance(node, ast.ImportFrom) and node.module and node.level == 0:
                mod_path = modules.get(node.module)
                for alias in node.names:
                    local = alias.asname or alias.name
                    sub_path = modules.get(f"{node.module}.{alias.name}")
                    if sub_path:
                        imported_modules[local] = sub_path
                    elif mod_path:
                        imported_routers[local] = (mod_path, alias.name)

        for node in ast.walk(tree):
            if not (isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute)):
                continue
            if not (isinstance(node.func.value, ast.Name) and node.func.value.id in app_names):
                continue
            attr = node.func.attr
            app_var = node.func.value.id

            if attr in ROUTE_METHODS:
                arg = _call_arg(node, 0, "path")
                route_path = _string_prefix(arg) if arg is not None else None
                if route_path and _is_api_path(route_path):
                    key = f"{path}:{node.lineno}:{route_path}"
                    findings.append(
                        Finding(
                            RULE_ROOT_API_ROUTE,
                            key,
                            f"{path}:{node.lineno} registers `{route_path}` on root `{app_var}.{attr}()`; "
                            "register `/api/*` routes on `api_app` instead",
                            allowlistable=False,
                        )
                    )
            elif attr == "mount":
                path_arg = _call_arg(node, 0, "path")
                mount_path = _string_prefix(path_arg) if path_arg is not None else None
                if mount_path and _is_api_path(mount_path):
                    mounted_app = _call_arg(node, 1, "app")
                    is_canonical_api_mount = mount_path == "/api" and isinstance(mounted_app, ast.Name) and mounted_app.id in api_app_names
                    if not is_canonical_api_mount:
                        key = f"{path}:{node.lineno}:mount:{mount_path}"
                        findings.append(
                            Finding(
                                RULE_ROOT_API_ROUTE,
                                key,
                                f"{path}:{node.lineno} mounts `{mount_path}` on root `{app_var}`; "
                                'only `app.mount("/api", api_app)` may bind `/api` on root `app`',
                                allowlistable=False,
                            )
                        )
            elif attr == "include_router":
                prefix_arg = None
                for kw in node.keywords:
                    if kw.arg == "prefix":
                        prefix_arg = kw.value
                prefix = _string_prefix(prefix_arg) if prefix_arg is not None else None
                if prefix and _is_api_path(prefix):
                    key = f"{path}:{node.lineno}:include_router:{prefix}"
                    findings.append(
                        Finding(
                            RULE_ROOT_API_ROUTE,
                            key,
                            f"{path}:{node.lineno} includes router with `prefix={prefix!r}` on root `{app_var}`; "
                            "register `/api/*` routers on `api_app` instead",
                            allowlistable=False,
                        )
                    )
                router_arg = _call_arg(node, 0, "router")
                resolved_router: tuple[str, str, str] | None = None
                if isinstance(router_arg, ast.Name) and router_arg.id in imported_routers:
                    mod_path, orig_symbol = imported_routers[router_arg.id]
                    resolved_router = (router_arg.id, mod_path, orig_symbol)
                elif (
                    isinstance(router_arg, ast.Attribute)
                    and isinstance(router_arg.value, ast.Name)
                    and router_arg.value.id in imported_modules
                ):
                    mod_path = imported_modules[router_arg.value.id]
                    resolved_router = (f"{router_arg.value.id}.{router_arg.attr}", mod_path, router_arg.attr)
                if resolved_router is not None:
                    label, mod_path, orig_symbol = resolved_router
                    for r_lineno, expr in _router_defines_api_path(mod_path, orig_symbol, sources, trees):
                        key = f"{path}:{node.lineno}:include_router:{mod_path}:{r_lineno}"
                        findings.append(
                            Finding(
                                RULE_ROOT_API_ROUTE,
                                key,
                                f"{path}:{node.lineno} includes `{label}` on root `{app_var}`, "
                                f"which defines `{expr}` at {mod_path}:{r_lineno}; register `/api/*` routes on `api_app`",
                                allowlistable=False,
                            )
                        )

    main_path = "server/zerg/main.py"
    if main_path in sources:
        inspect_app_calls(main_path, {"app"}, {"api_app"})

    # Also catch any non-QA module that imports `app` from `zerg.main` and registers `/api/*` routes on it.
    for path, source in sources.items():
        if path == main_path or path.startswith("server/zerg/qa/"):
            continue
        if "zerg.main" not in source:
            continue
        tree = trees.setdefault(path, ast.parse(source, filename=path))
        app_aliases: set[str] = set()
        api_app_aliases: set[str] = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.ImportFrom) and node.module == "zerg.main":
                for alias in node.names:
                    if alias.name == "app":
                        app_aliases.add(alias.asname or alias.name)
                    elif alias.name == "api_app":
                        api_app_aliases.add(alias.asname or alias.name)
        if app_aliases:
            inspect_app_calls(path, app_aliases, api_app_aliases)

    return sorted(findings, key=lambda f: f.key)


# --- Rule 5: agents-base ---------------------------------------------------


def _base_name(expr: ast.expr) -> str | None:
    if isinstance(expr, ast.Name):
        return expr.id
    if isinstance(expr, ast.Attribute):
        return expr.attr
    return None


def _class_declares_tablename(cls: ast.ClassDef) -> bool:
    for stmt in cls.body:
        if isinstance(stmt, ast.Assign):
            if any(isinstance(t, ast.Name) and t.id == "__tablename__" for t in stmt.targets):
                return True
        elif isinstance(stmt, ast.AnnAssign):
            if isinstance(stmt.target, ast.Name) and stmt.target.id == "__tablename__":
                return True
    return False


def _imports_agents_base(tree: ast.AST) -> bool:
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom):
            if any(a.name == "AgentsBase" for a in node.names):
                return True
    return False


def check_agents_base(sources: Mapping[str, str], trees: dict[str, ast.AST]) -> list[Finding]:
    findings: list[Finding] = []
    for path, source in sources.items():
        if not path.startswith("server/zerg/models/"):
            continue
        filename = path.rsplit("/", 1)[-1]
        is_agents_file = filename == "agents.py" or filename.startswith("agents_")
        if not is_agents_file and "AgentsBase" not in source:
            continue
        tree = trees.setdefault(path, ast.parse(source, filename=path))
        if not is_agents_file and not _imports_agents_base(tree):
            continue
        base_aliases = {"Base"}
        agents_base_aliases = {"AgentsBase"}
        for node in ast.walk(tree):
            if isinstance(node, ast.ImportFrom):
                for alias in node.names:
                    if alias.name == "Base" and alias.asname:
                        base_aliases.add(alias.asname)
                    elif alias.name == "AgentsBase" and alias.asname:
                        agents_base_aliases.add(alias.asname)
        for node in ast.walk(tree):
            if not isinstance(node, ast.ClassDef):
                continue
            base_names = {name for base in node.bases if (name := _base_name(base))}
            if base_names & base_aliases:
                key = f"{path}:{node.name}"
                findings.append(
                    Finding(
                        RULE_AGENTS_BASE,
                        key,
                        f"{path}:{node.lineno} `class {node.name}(Base)` must inherit from `AgentsBase`, not `Base`",
                        allowlistable=False,
                    )
                )
            elif _class_declares_tablename(node) and not (base_names & agents_base_aliases):
                key = f"{path}:{node.name}"
                findings.append(
                    Finding(
                        RULE_AGENTS_BASE,
                        key,
                        f"{path}:{node.lineno} ORM model `class {node.name}` declares `__tablename__` without inheriting from `AgentsBase`",
                        allowlistable=False,
                    )
                )
    return sorted(findings, key=lambda f: f.key)


# --- Orchestration & shrink-only allowlist ---------------------------------


def collect_findings(sources: Mapping[str, str]) -> list[Finding]:
    modules = {module: path for path in sources if (module := _module_of(path))}
    trees: dict[str, ast.AST] = {}
    findings: list[Finding] = []
    findings.extend(check_layer_imports(sources, trees, modules))
    findings.extend(check_router_db_commits(sources, trees))
    findings.extend(check_legacy_runtime_state(sources, trees))
    findings.extend(check_root_api_routes(sources, trees, modules))
    findings.extend(check_agents_base(sources, trees))
    return findings


def parse_allowlist(text: str) -> tuple[dict[AllowKey, str], list[str]]:
    entries: dict[AllowKey, str] = {}
    problems: list[str] = []
    for number, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        body, sep, reason = line.partition("#")
        rule, colon, key = (part.strip() for part in body.partition(":"))
        if not (colon and rule and key):
            problems.append(f"{ALLOWLIST}:{number}: expected `<rule>: <key>  # <reason>`, got: {line}")
        elif rule not in ALLOWLISTABLE_RULES:
            problems.append(f"{ALLOWLIST}:{number}: rule `{rule}` is not allowlistable (allowed: {', '.join(sorted(ALLOWLISTABLE_RULES))})")
        elif rule == RULE_LAYER_IMPORT and not _is_layer_import_allowlistable(key):
            problems.append(
                f"{ALLOWLIST}:{number}: layer-import `{key}` is not allowlistable "
                "(only grandfathered `server/zerg/services/* -> server/zerg/routers/*` edges may appear here)"
            )
        elif not (sep and reason.strip()):
            problems.append(f"{ALLOWLIST}:{number}: `{rule}: {key}` has no reason")
        elif (rule, key) in entries:
            problems.append(f"{ALLOWLIST}:{number}: duplicate entry `{rule}: {key}`")
        else:
            entries[(rule, key)] = reason.strip()
    return entries, problems


def evaluate_findings(
    findings: Iterable[Finding],
    allowed: Mapping[AllowKey, str],
    base_allowed: Mapping[AllowKey, str] | None = None,
) -> list[str]:
    problems: list[str] = []
    active_allowlistable: dict[AllowKey, Finding] = {}
    for finding in findings:
        if not finding.allowlistable:
            problems.append(f"[{finding.rule}] {finding.detail}")
        else:
            active_allowlistable[finding.allow_key] = finding

    for allow_key in sorted(set(active_allowlistable) - set(allowed)):
        finding = active_allowlistable[allow_key]
        problems.append(
            f"new [{finding.rule}] violation: {finding.detail}\n    Fix the violation; `{ALLOWLIST}` only shrinks (do not add new entries)."
        )

    for rule, key in sorted(set(allowed) - set(active_allowlistable)):
        problems.append(f"stale allowlist entry, violation is gone: delete `{rule}: {key}` from {ALLOWLIST}")

    if base_allowed is not None:
        for rule, key in sorted(set(allowed) - set(base_allowed)):
            problems.append(
                f"{ALLOWLIST} grew: `{rule}: {key}` is not in the base; the allowlist only shrinks "
                "(if you did not add it, your branch is behind the base: rebase first)"
            )

    return problems


# --- git helpers & CLI -----------------------------------------------------


def _base_allowlist(root: Path, base: str) -> dict[AllowKey, str] | None:
    done = subprocess.run(["git", "-C", str(root), "show", f"{base}:{ALLOWLIST}"], capture_output=True, text=True)
    if done.returncode:
        if subprocess.run(["git", "-C", str(root), "cat-file", "-e", f"{base}^{{commit}}"], capture_output=True).returncode:
            raise SystemExit(f"--base {base}: not a commit in this checkout")
        print(f"backend boundaries: {base} has no {ALLOWLIST}; skipping the only-shrinks comparison")
        return None
    entries, problems = parse_allowlist(done.stdout)
    if problems:
        raise SystemExit(f"--base {base}: its allowlist does not parse: {problems[0]}")
    return entries


def export_tree(root: Path, rev: str, destination: Path) -> None:
    wanted = ["server/zerg", ALLOWLIST]
    present = [
        path
        for path in wanted
        if subprocess.run(["git", "-C", str(root), "cat-file", "-e", f"{rev}:{path}"], capture_output=True).returncode == 0
    ]
    done = subprocess.run(["git", "-C", str(root), "archive", "--format=tar", rev, "--", *present], capture_output=True)
    if done.returncode:
        raise SystemExit(f"--rev {rev}: git archive failed: {done.stderr.decode(errors='replace').strip()[:300]}")
    options = {"filter": "data"} if hasattr(tarfile, "data_filter") else {}
    with tarfile.open(fileobj=io.BytesIO(done.stdout)) as archive:
        archive.extractall(destination, **options)


def cmd_check(args: argparse.Namespace) -> int:
    root = Path(args.root)
    with tempfile.TemporaryDirectory() as scratch:
        tree = root
        if args.rev:
            tree = Path(scratch)
            export_tree(root, args.rev, tree)
        allowlist = tree / ALLOWLIST
        allowed, problems = parse_allowlist(allowlist.read_text(encoding="utf-8") if allowlist.is_file() else "")
        base_allowed = _base_allowlist(root, args.base) if args.base else None
        findings = collect_findings(read_sources(tree))
        problems += evaluate_findings(findings, allowed, base_allowed)
        for problem in problems:
            print(problem, file=sys.stderr)
        if problems:
            print(f"backend boundaries: {len(problems)} problem(s)", file=sys.stderr)
            return 1
        counts: dict[str, int] = {}
        for finding in findings:
            counts[finding.rule] = counts.get(finding.rule, 0) + 1
        summary = ", ".join(f"{count} {rule}" for rule, count in sorted(counts.items())) or "none"
        print(f"backend boundaries: OK (allowlisted: {summary}; 0 new violations)")
    return 0


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if not argv or argv[0].startswith("-"):
        argv.insert(0, "check")
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    check = sub.add_parser("check", help="fail on backend boundary violations outside the shrink-only allowlist")
    check.add_argument("--root", default=str(REPO_ROOT), help="checkout to read (default: this one)")
    check.add_argument("--rev", help="check the tree of this commit instead of the working tree")
    check.add_argument("--base", help="git revision whose allowlist this one must not exceed")
    args = parser.parse_args(argv)
    return {"check": cmd_check}[args.command](args)


if __name__ == "__main__":
    raise SystemExit(main())

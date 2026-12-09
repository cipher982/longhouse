#!/usr/bin/env python3
"""Unit and integration tests for scripts/ci/check_backend_boundaries.py."""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "ci" / "check_backend_boundaries.py"

spec = importlib.util.spec_from_file_location("check_backend_boundaries", SCRIPT)
assert spec is not None and spec.loader is not None
bb = importlib.util.module_from_spec(spec)
sys.modules["check_backend_boundaries"] = bb
spec.loader.exec_module(bb)


def _git(cwd: Path, *args: str) -> str:
    done = subprocess.run(
        ["git", "-C", str(cwd), *args],
        capture_output=True,
        text=True,
        check=True,
    )
    return done.stdout.strip()


def _write_tree(root: Path, files: dict[str, str]) -> None:
    for rel, content in files.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


class LayerImportsTests(unittest.TestCase):
    def test_allowed_directions_pass(self) -> None:
        sources = {
            "server/zerg/__init__.py": "",
            "server/zerg/models/__init__.py": "",
            "server/zerg/models/user.py": "from zerg.models import agents\n",
            "server/zerg/models/agents.py": "AgentsBase = object\n",
            "server/zerg/catalogd/__init__.py": "",
            "server/zerg/catalogd/client.py": "from zerg.models import user\nfrom zerg.services import helper\n",
            "server/zerg/searchd/__init__.py": "",
            "server/zerg/searchd/index.py": "from zerg.models import user\nfrom zerg.services import helper\n",
            "server/zerg/services/__init__.py": "",
            "server/zerg/services/helper.py": "from zerg.models import user\nfrom zerg.catalogd import client\nfrom zerg.searchd import index\n",
            "server/zerg/routers/__init__.py": "",
            "server/zerg/routers/items.py": "from zerg.services import helper\nfrom zerg.models import user\n",
        }
        findings = bb.collect_findings(sources)
        self.assertEqual(findings, [])

    def test_models_importing_services_or_routers_fails_and_is_not_allowlistable(self) -> None:
        sources = {
            "server/zerg/__init__.py": "",
            "server/zerg/models/__init__.py": "",
            "server/zerg/services/__init__.py": "",
            "server/zerg/services/a.py": "",
            "server/zerg/services/b.py": "",
            "server/zerg/routers/__init__.py": "",
            "server/zerg/routers/r.py": "",
            "server/zerg/models/bad_abs.py": "import zerg.services.a\n",
            "server/zerg/models/bad_rel.py": "from ..services import b\nfrom .. import routers\n",
            "server/zerg/models/bad_dyn.py": ('from importlib import import_module as load\nload("zerg.routers.r")\n'),
        }
        findings = bb.collect_findings(sources)
        keys = {(f.rule, f.key, f.allowlistable) for f in findings}
        self.assertEqual(
            keys,
            {
                (bb.RULE_LAYER_IMPORT, "server/zerg/models/bad_abs.py -> server/zerg/services/a.py", False),
                (bb.RULE_LAYER_IMPORT, "server/zerg/models/bad_rel.py -> server/zerg/services/b.py", False),
                (bb.RULE_LAYER_IMPORT, "server/zerg/models/bad_rel.py -> server/zerg/routers/__init__.py", False),
                (bb.RULE_LAYER_IMPORT, "server/zerg/models/bad_dyn.py -> server/zerg/routers/r.py", False),
            },
        )

    def test_models_bare_package_imports_caught_with_or_without_package_init(self) -> None:
        base_files = {
            "server/zerg/models/bad_import_pkg.py": "import zerg.services\nimport zerg.routers\n",
            "server/zerg/models/bad_from_pkg.py": "from zerg import services, routers\n",
        }
        expected = {
            (bb.RULE_LAYER_IMPORT, "server/zerg/models/bad_import_pkg.py -> server/zerg/services/__init__.py", False),
            (bb.RULE_LAYER_IMPORT, "server/zerg/models/bad_import_pkg.py -> server/zerg/routers/__init__.py", False),
            (bb.RULE_LAYER_IMPORT, "server/zerg/models/bad_from_pkg.py -> server/zerg/services/__init__.py", False),
            (bb.RULE_LAYER_IMPORT, "server/zerg/models/bad_from_pkg.py -> server/zerg/routers/__init__.py", False),
        }

        # Without any __init__.py (exercises resolve() fallback directly)
        findings_no_init = bb.collect_findings(dict(base_files))
        self.assertEqual({(f.rule, f.key, f.allowlistable) for f in findings_no_init}, expected)

        # With server/zerg/__init__.py only (namespace subpackages must not collapse to zerg/__init__.py)
        findings_root_init_only = bb.collect_findings({"server/zerg/__init__.py": "", **base_files})
        self.assertEqual({(f.rule, f.key, f.allowlistable) for f in findings_root_init_only}, expected)

        # With full package __init__.py files
        findings_with_init = bb.collect_findings(
            {
                "server/zerg/__init__.py": "",
                "server/zerg/services/__init__.py": "",
                "server/zerg/routers/__init__.py": "",
                **base_files,
            }
        )
        self.assertEqual({(f.rule, f.key, f.allowlistable) for f in findings_with_init}, expected)

    def test_catalogd_and_searchd_importing_routers_fails_without_allowlist(self) -> None:
        sources = {
            "server/zerg/__init__.py": "",
            "server/zerg/routers/__init__.py": "",
            "server/zerg/routers/search.py": "",
            "server/zerg/catalogd/c.py": "from zerg.routers.search import x\n",
            "server/zerg/searchd/s.py": "from ..routers import search\n",
        }
        findings = bb.collect_findings(sources)
        self.assertEqual(
            {(f.rule, f.key, f.allowlistable) for f in findings},
            {
                (bb.RULE_LAYER_IMPORT, "server/zerg/catalogd/c.py -> server/zerg/routers/search.py", False),
                (bb.RULE_LAYER_IMPORT, "server/zerg/searchd/s.py -> server/zerg/routers/search.py", False),
            },
        )

    def test_services_importing_routers_ratchet(self) -> None:
        sources = {
            "server/zerg/__init__.py": "",
            "server/zerg/routers/__init__.py": "",
            "server/zerg/routers/agents.py": "",
            "server/zerg/services/legacy.py": "from zerg.routers.agents import read_thing\n",
        }
        findings = bb.collect_findings(sources)
        self.assertEqual(len(findings), 1)
        self.assertTrue(findings[0].allowlistable)

        # Unlisted fails
        problems = bb.evaluate_findings(findings, {})
        self.assertEqual(len(problems), 1)
        self.assertIn("new [layer-import] violation", problems[0])

        # Allowlisted passes
        allowed = {(bb.RULE_LAYER_IMPORT, "server/zerg/services/legacy.py -> server/zerg/routers/agents.py"): "grandfathered"}
        self.assertEqual(bb.evaluate_findings(findings, allowed), [])

        # Once removed, stale allowlist entry fails
        clean_sources = dict(sources)
        clean_sources["server/zerg/services/legacy.py"] = "x = 1\n"
        problems = bb.evaluate_findings(bb.collect_findings(clean_sources), allowed)
        self.assertEqual(len(problems), 1)
        self.assertIn("stale allowlist entry", problems[0])


class RouterDbCommitTests(unittest.TestCase):
    def test_commit_outside_routers_is_ignored(self) -> None:
        sources = {
            "server/zerg/services/writer.py": "def save(db):\n    db.commit()\n",
            "server/zerg/routers/clean.py": "# db.commit() in comment is ignored\ndef ok():\n    return 1\n",
        }
        self.assertEqual(bb.collect_findings(sources), [])

    def test_commit_in_routers_detected_with_enclosing_symbol(self) -> None:
        sources = {
            "server/zerg/routers/bad.py": (
                "db.commit()\n"
                "def handler(db):\n"
                "    db.commit()\n"
                "async def async_handler(session):\n"
                "    session.commit()\n"
                "class RouteHelper:\n"
                "    def persist(self, db):\n"
                "        db.commit()\n"
                "def outer(db):\n"
                "    def inner():\n"
                "        db.commit()\n"
                "    inner()\n"
            ),
        }
        findings = bb.collect_findings(sources)
        self.assertEqual(
            {(f.rule, f.key) for f in findings},
            {
                (bb.RULE_ROUTER_DB_COMMIT, "server/zerg/routers/bad.py:<module>"),
                (bb.RULE_ROUTER_DB_COMMIT, "server/zerg/routers/bad.py:handler"),
                (bb.RULE_ROUTER_DB_COMMIT, "server/zerg/routers/bad.py:async_handler"),
                (bb.RULE_ROUTER_DB_COMMIT, "server/zerg/routers/bad.py:RouteHelper.persist"),
                (bb.RULE_ROUTER_DB_COMMIT, "server/zerg/routers/bad.py:outer.inner"),
            },
        )

    def test_router_commit_allowlist_and_stale(self) -> None:
        sources = {"server/zerg/routers/tokens.py": "def validate(db):\n    db.commit()\n"}
        allowed = {(bb.RULE_ROUTER_DB_COMMIT, "server/zerg/routers/tokens.py:validate"): "legacy"}
        self.assertEqual(bb.evaluate_findings(bb.collect_findings(sources), allowed), [])

        sources["server/zerg/routers/tokens.py"] = "def validate(db):\n    return None\n"
        problems = bb.evaluate_findings(bb.collect_findings(sources), allowed)
        self.assertEqual(len(problems), 1)
        self.assertIn("stale allowlist entry", problems[0])


class LegacyRuntimeStateTests(unittest.TestCase):
    def test_comments_and_docstrings_are_ignored(self) -> None:
        sources = {
            "server/zerg/services/state.py": (
                '"""session_runtime_state is legacy; read catalogd facts instead."""\n'
                "# Never read SessionRuntimeState\n"
                "def get_state():\n"
                '    """Replaces session_runtime_state."""\n'
                "    return 'idle'\n"
            ),
        }
        self.assertEqual(bb.collect_findings(sources), [])

    def test_code_and_sql_references_detected(self) -> None:
        sources = {
            "server/zerg/db_migrations.py": (
                '_TABLES: tuple[str, ...] = ("events", "session_runtime_state")\n'
                "def check(conn):\n"
                '    return conn.execute("SELECT 1 FROM session_runtime_state")\n'
            ),
            "server/zerg/services/bad.py": (
                "from zerg.models import SessionRuntimeState\n"
                "def read(db, obj):\n"
                "    _ = obj.session_runtime_state\n"
                '    return f"SELECT * FROM session_runtime_state WHERE id={db}"\n'
            ),
        }
        findings = bb.collect_findings(sources)
        self.assertEqual(
            {(f.rule, f.key) for f in findings},
            {
                (bb.RULE_LEGACY_RUNTIME_STATE, "server/zerg/db_migrations.py:_TABLES"),
                (bb.RULE_LEGACY_RUNTIME_STATE, "server/zerg/db_migrations.py:check"),
                (bb.RULE_LEGACY_RUNTIME_STATE, "server/zerg/services/bad.py:<module>"),
                (bb.RULE_LEGACY_RUNTIME_STATE, "server/zerg/services/bad.py:read"),
            },
        )


class RootApiRouteTests(unittest.TestCase):
    def test_valid_main_setup_passes(self) -> None:
        sources = {
            "server/zerg/__init__.py": "",
            "server/zerg/routers/__init__.py": "",
            "server/zerg/routers/metrics.py": (
                "from fastapi import APIRouter\nrouter = APIRouter()\n@router.get(\"/metrics\")\ndef metrics(): return 'ok'\n"
            ),
            "server/zerg/routers/sessions.py": (
                "from fastapi import APIRouter\n"
                'router = APIRouter(prefix="/agents")\n'
                '@router.get("/sessions")\n'
                "def list_sessions(): return []\n"
            ),
            "server/zerg/main.py": (
                "from fastapi import FastAPI\n"
                "from zerg.routers.metrics import router as metrics_router\n"
                "from zerg.routers.sessions import router as sessions_router\n"
                "app = FastAPI()\n"
                "api_app = FastAPI()\n"
                "api_app.include_router(sessions_router)\n"
                "app.include_router(metrics_router)\n"
                'app.mount("/api", api_app)\n'
                '@app.get("/config.js")\n'
                "def config(): return ''\n"
                '@app.api_route("/{path:path}", methods=["GET"])\n'
                "def spa(path: str): return path\n"
            ),
        }
        self.assertEqual(bb.collect_findings(sources), [])

    def test_direct_api_routes_and_bad_mounts_on_root_app_fail(self) -> None:
        sources = {
            "server/zerg/__init__.py": "",
            "server/zerg/main.py": (
                "from fastapi import FastAPI\n"
                "app = FastAPI()\n"
                "api_app = FastAPI()\n"
                "other_app = FastAPI()\n"
                '@app.get("/api/foo")\n'
                "def a(): pass\n"
                '@app.post(path="/api")\n'
                "def b(): pass\n"
                '@app.websocket("/api/ws")\n'
                "def c(): pass\n"
                'app.add_api_route("/api/added", a)\n'
                'app.mount("/api/sub", api_app)\n'
                'app.mount("/api", other_app)\n'
                'app.include_router(other_app, prefix="/api/v2")\n'
            ),
        }
        findings = bb.collect_findings(sources)
        self.assertEqual(len(findings), 7)
        self.assertTrue(all(f.rule == bb.RULE_ROOT_API_ROUTE and not f.allowlistable for f in findings))

    def test_root_include_router_with_api_prefix_or_route_in_router_module_fails(self) -> None:
        sources = {
            "server/zerg/__init__.py": "",
            "server/zerg/routers/__init__.py": "",
            "server/zerg/routers/prefixed.py": ('from fastapi import APIRouter\nrouter = APIRouter(prefix="/api/secret")\n'),
            "server/zerg/routers/direct.py": (
                "from fastapi import APIRouter\nrouter = APIRouter()\n@router.get(\"/api/ping\")\ndef ping(): return 'pong'\n"
            ),
            "server/zerg/main.py": (
                "from fastapi import FastAPI\n"
                "from zerg.routers.prefixed import router as prefixed_router\n"
                "from zerg.routers import direct\n"
                "app = FastAPI()\n"
                "app.include_router(prefixed_router)\n"
                "app.include_router(direct.router)\n"
            ),
        }
        findings = bb.collect_findings(sources)
        self.assertEqual(len(findings), 2)
        self.assertTrue(all(f.rule == bb.RULE_ROOT_API_ROUTE for f in findings))

    def test_imported_root_app_in_other_module_fails(self) -> None:
        sources = {
            "server/zerg/__init__.py": "",
            "server/zerg/main.py": "from fastapi import FastAPI\napp = FastAPI()\napi_app = FastAPI()\n",
            "server/zerg/routers/sneaky.py": (
                'from zerg.main import app as root_app\n@root_app.get("/api/sneaky")\ndef sneaky(): return {}\n'
            ),
        }
        findings = bb.collect_findings(sources)
        self.assertEqual(len(findings), 1)
        self.assertEqual(findings[0].rule, bb.RULE_ROOT_API_ROUTE)


class AgentsBaseTests(unittest.TestCase):
    def test_valid_models_pass(self) -> None:
        sources = {
            "server/zerg/models/agents.py": (
                "from enum import Enum\n"
                "from zerg.database import Base\n"
                "AgentsBase = Base\n"
                "class Kind(str, Enum):\n"
                '    A = "a"\n'
                "class AgentSession(AgentsBase):\n"
                '    __tablename__ = "sessions"\n'
            ),
            "server/zerg/models/machine_presence.py": (
                'from zerg.models.agents import AgentsBase\nclass MachinePresence(AgentsBase):\n    __tablename__ = "machine_presence"\n'
            ),
            "server/zerg/models/user.py": ('from zerg.database import Base\nclass User(Base):\n    __tablename__ = "users"\n'),
            "server/zerg/models/live_store.py": (
                'class LiveBase: pass\nclass LiveSession(LiveBase):\n    __tablename__ = "live_sessions"\n'
            ),
        }
        self.assertEqual(bb.collect_findings(sources), [])

    def test_agents_models_using_base_or_missing_agents_base_fail(self) -> None:
        sources = {
            "server/zerg/models/agents.py": (
                "from zerg.database import Base\n"
                "from zerg.database import Base as DBBase\n"
                "AgentsBase = Base\n"
                "class WrongBase(Base):\n"
                '    __tablename__ = "wrong_base"\n'
                "class WrongAlias(DBBase):\n"
                '    __tablename__ = "wrong_alias"\n'
                "class MissingBase(object):\n"
                '    __tablename__ = "missing_base"\n'
            ),
            "server/zerg/models/agents_extra.py": (
                'from zerg.database import Base\nclass ExtraWrong(Base):\n    __tablename__ = "extra_wrong"\n'
            ),
            "server/zerg/models/machine_presence.py": (
                "from zerg.database import Base\n"
                "from zerg.models.agents import AgentsBase\n"
                "class Good(AgentsBase):\n"
                '    __tablename__ = "good"\n'
                "class BadMixed(Base):\n"
                '    __tablename__ = "bad_mixed"\n'
            ),
        }
        findings = bb.collect_findings(sources)
        self.assertEqual(
            {(f.rule, f.key, f.allowlistable) for f in findings},
            {
                (bb.RULE_AGENTS_BASE, "server/zerg/models/agents.py:WrongBase", False),
                (bb.RULE_AGENTS_BASE, "server/zerg/models/agents.py:WrongAlias", False),
                (bb.RULE_AGENTS_BASE, "server/zerg/models/agents.py:MissingBase", False),
                (bb.RULE_AGENTS_BASE, "server/zerg/models/agents_extra.py:ExtraWrong", False),
                (bb.RULE_AGENTS_BASE, "server/zerg/models/machine_presence.py:BadMixed", False),
            },
        )


class AllowlistAndCliTests(unittest.TestCase):
    def test_parse_allowlist_rejects_bad_and_unallowlistable_entries(self) -> None:
        text = "\n".join(
            [
                "# comment",
                "malformed line without colon",
                "unknown-rule: foo  # reason",
                "root-api-route: server/zerg/main.py:1:/api/x  # nope",
                "agents-base: server/zerg/models/agents.py:Foo  # nope",
                "layer-import: server/zerg/models/a.py -> server/zerg/services/b.py  # forbidden layer",
                "layer-import: server/zerg/services/a.py -> server/zerg/routers/b.py",
                "router-db-commit: server/zerg/routers/x.py:fn  # ok",
                "router-db-commit: server/zerg/routers/x.py:fn  # duplicate",
            ]
        )
        entries, problems = bb.parse_allowlist(text)
        self.assertEqual(entries, {(bb.RULE_ROUTER_DB_COMMIT, "server/zerg/routers/x.py:fn"): "ok"})
        self.assertEqual(len(problems), 7)

    def test_base_ratchet_enforces_shrink_only_across_commits(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _git(repo, "init", "-q")
            _git(repo, "config", "user.email", "test@example.com")
            _git(repo, "config", "user.name", "Test")

            _write_tree(
                repo,
                {
                    "server/zerg/__init__.py": "",
                    "server/zerg/routers/__init__.py": "",
                    "server/zerg/routers/a.py": "def fn(db):\n    db.commit()\n",
                    "server/zerg/routers/b.py": "def fn(db):\n    db.commit()\n",
                    bb.ALLOWLIST: (
                        "router-db-commit: server/zerg/routers/a.py:fn  # legacy a\n"
                        "router-db-commit: server/zerg/routers/b.py:fn  # legacy b\n"
                    ),
                },
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "base")
            base_sha = _git(repo, "rev-parse", "HEAD")

            # Same allowlist passes against --base
            done = subprocess.run(
                [sys.executable, str(SCRIPT), "check", "--root", str(repo), "--base", base_sha],
                capture_output=True,
                text=True,
            )
            self.assertEqual(done.returncode, 0, done.stderr)

            # Shrinking allowlist (fixing b.py and deleting its line) passes against --base
            _write_tree(
                repo,
                {
                    "server/zerg/routers/b.py": "def fn(db):\n    return None\n",
                    bb.ALLOWLIST: "router-db-commit: server/zerg/routers/a.py:fn  # legacy a\n",
                },
            )
            done = subprocess.run(
                [sys.executable, str(SCRIPT), "check", "--root", str(repo), "--base", base_sha],
                capture_output=True,
                text=True,
            )
            self.assertEqual(done.returncode, 0, done.stderr)

            # Growing allowlist with a new entry fails against --base even when code matches
            _write_tree(
                repo,
                {
                    "server/zerg/routers/c.py": "def fn(db):\n    db.commit()\n",
                    bb.ALLOWLIST: (
                        "router-db-commit: server/zerg/routers/a.py:fn  # legacy a\n"
                        "router-db-commit: server/zerg/routers/c.py:fn  # tried to sneak in\n"
                    ),
                },
            )
            done = subprocess.run(
                [sys.executable, str(SCRIPT), "check", "--root", str(repo), "--base", base_sha],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("grew", done.stderr)

            # --rev checks the committed base snapshot even with a dirty working tree
            done = subprocess.run(
                [sys.executable, str(SCRIPT), "check", "--root", str(repo), "--rev", base_sha, "--base", base_sha],
                capture_output=True,
                text=True,
            )
            self.assertEqual(done.returncode, 0, done.stderr)

    def test_makefile_and_real_repo_wiring(self) -> None:
        makefile = (ROOT / "Makefile").read_text(encoding="utf-8")
        self.assertIn(
            "validate-backend-boundaries",
            makefile.split("VALIDATE_MEMBERS :=")[1].split("\n\n")[0],
        )
        target = makefile.split("validate-backend-boundaries: ##")[1].split("\n\n")[0]
        self.assertIn("scripts/tests/backend-boundaries.test.py", target)
        self.assertIn("scripts/ci/check_backend_boundaries.py check", target)

        done = subprocess.run(
            [sys.executable, str(SCRIPT), "check", "--root", str(ROOT)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("backend boundaries: OK", done.stdout)


if __name__ == "__main__":
    unittest.main()

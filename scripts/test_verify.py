#!/usr/bin/env python3
"""Unit tests for scripts/verify.py."""

from __future__ import annotations

import io
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import verify  # noqa: E402


class VerifyGateTests(unittest.TestCase):
    def test_build_gate_env_discovers_cargo_and_highest_node20(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            home = Path(td)
            cargo_bin = home / ".cargo" / "bin"
            cargo_bin.mkdir(parents=True)
            (cargo_bin / "cargo").write_text("#!/bin/sh\n", encoding="utf-8")
            for ver in ("v18.20.0", "v20.19.1", "v22.4.0"):
                nb = home / ".nvm" / "versions" / "node" / ver / "bin"
                nb.mkdir(parents=True)
                (nb / "node").write_text("#!/bin/sh\n", encoding="utf-8")
            env = verify.build_gate_env(home, {"HOME": str(home), "PATH": "/nonexistent"})
            parts = env["PATH"].split(":")
            self.assertEqual(parts[0], str(home / ".nvm" / "versions" / "node" / "v22.4.0" / "bin"))
            self.assertIn(str(cargo_bin), parts)
            self.assertEqual(env["CARGO_TARGET_DIR"], str((home / "hub" / "target").resolve()))

    def test_run_verify_stops_on_first_failure_and_reports_error(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gates = [
                verify.Gate("step1", (sys.executable, "-c", "print('ok')")),
                verify.Gate("step2", (sys.executable, "-c", "import sys; sys.stderr.write('bad lint\\n'); sys.exit(1)")),
                verify.Gate("step3", (sys.executable, "-c", "print('should not run')")),
            ]
            ok, results = verify.run_verify(root, gates, env={"PATH": "/usr/bin:/bin"})
            self.assertFalse(ok)
            self.assertEqual([r["name"] for r in results], ["step1", "step2"])
            self.assertTrue(results[0]["ok"])
            self.assertFalse(results[1]["ok"])
            self.assertIn("bad lint", results[1]["error"])

    def test_auto_e2e_on_ui_skips_when_playwright_chromium_missing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            with (
                mock.patch.object(verify, "changed_ui_paths", return_value=True),
                mock.patch.object(verify, "playwright_chromium_available", return_value=False),
            ):
                gates_auto = verify.select_gates(root, auto_e2e_on_ui=True)
                self.assertNotIn("web_e2e", [g.name for g in gates_auto])
                gates_explicit = verify.select_gates(root, include_e2e=True)
                self.assertIn("web_e2e", [g.name for g in gates_explicit])

    def test_build_gate_env_isolates_cache_in_workspace_write_and_preserves_readonly(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            wt = Path(td) / "worktree"
            wt.mkdir(parents=True)
            outside_target = str(Path(td) / "outside-ro-target")

            # Readonly keeps external cache env untouched and never creates `.cache`.
            env_ro = verify.build_gate_env(
                wt,
                {
                    "HOME": td,
                    "PATH": "/usr/bin:/bin",
                    "AGENCT_SANDBOX": "readonly",
                    "AGENCT_ISOLATION": "bwrap",
                    "CARGO_TARGET_DIR": outside_target,
                },
            )
            self.assertEqual(env_ro["CARGO_TARGET_DIR"], outside_target)
            self.assertFalse((wt / ".cache").exists())

            # Workspace-write inside OS sandbox converges CARGO_TARGET_DIR & NPM_CONFIG_CACHE into <worktree>/.cache.
            env_rw = verify.build_gate_env(
                wt,
                {
                    "HOME": td,
                    "PATH": "/usr/bin:/bin",
                    "AGENCT_SANDBOX": "workspace-write",
                    "AGENCT_ISOLATION": "bwrap",
                    "CARGO_TARGET_DIR": outside_target,
                },
            )
            self.assertEqual(env_rw["CARGO_TARGET_DIR"], str((wt / ".cache" / "target").resolve()))
            self.assertEqual(env_rw["NPM_CONFIG_CACHE"], str((wt / ".cache" / "npm").resolve()))
            self.assertEqual((wt / ".cache" / ".gitignore").read_text(encoding="utf-8"), "*\n")

    def test_resolve_main_repo_finds_single_child_git_repo_under_non_git_parent(self) -> None:
        if not verify.shutil.which("git"):
            self.skipTest("git unavailable")
        with tempfile.TemporaryDirectory() as td:
            parent = Path(td) / "parent"
            child = parent / "agenct"
            child.mkdir(parents=True)
            subprocess.run(["git", "init", "-b", "master"], cwd=str(child), check=True, capture_output=True)
            stderr_buf = io.StringIO()
            with mock.patch("sys.stderr", stderr_buf):
                resolved = verify.resolve_main_repo(parent)
            self.assertEqual(resolved, child.resolve())
            self.assertIn("not a git repository", stderr_buf.getvalue())


if __name__ == "__main__":
    unittest.main()

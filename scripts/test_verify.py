#!/usr/bin/env python3
"""Unit tests for scripts/verify.py."""

from __future__ import annotations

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


if __name__ == "__main__":
    unittest.main()

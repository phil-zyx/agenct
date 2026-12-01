#!/usr/bin/env python3
"""Deterministic repository verification gate runner for Agenct.

Designed to be invoked both locally and as `agenct-node.py --verify-cmd "python3 scripts/verify.py"`
inside isolated git worktrees. Automatically resolves headless cargo/Node>=20 PATH and reuses
the main repository's Cargo target cache when running inside a linked worktree.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

UI_PATH_PREFIXES = ("hub/web/", "scripts/e2e_", "scripts/test_web_helpers.mjs")


@dataclasses.dataclass(frozen=True)
class Gate:
    name: str
    argv: tuple[str, ...]
    timeout: int = 600


DEFAULT_GATES: tuple[Gate, ...] = (
    Gate("rust_fmt", ("cargo", "fmt", "--manifest-path", "hub/Cargo.toml", "--", "--check"), 120),
    Gate(
        "rust_clippy",
        ("cargo", "clippy", "--manifest-path", "hub/Cargo.toml", "--all-targets", "--", "-D", "warnings"),
        600,
    ),
    Gate("rust_test", ("cargo", "test", "--manifest-path", "hub/Cargo.toml"), 600),
    Gate("py_node_test", (sys.executable, "-m", "unittest", "discover", "-s", "node", "-p", "test_*.py", "-v"), 300),
    Gate("py_scripts_test", (sys.executable, "-m", "unittest", "discover", "-s", "scripts", "-p", "test_*.py", "-v"), 300),
    Gate("py_compile", (sys.executable, "-m", "py_compile", "node/agenct-node.py", "scripts/backup.py", "scripts/verify.py"), 60),
    Gate("web_check", ("npm", "run", "check"), 120),
    Gate("web_test", ("npm", "run", "test:web"), 120),
)

E2E_GATE = Gate("web_e2e", ("npm", "run", "test:e2e"), 600)


def _semver(raw: str) -> tuple[int, int, int] | None:
    m = re.search(r"v?(\d+)\.(\d+)\.(\d+)", raw)
    return (int(m.group(1)), int(m.group(2)), int(m.group(3))) if m else None


def _node_major(node_bin: str) -> int:
    try:
        proc = subprocess.run([node_bin, "-v"], text=True, capture_output=True, timeout=5, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return 0
    ver = _semver(proc.stdout.strip())
    return ver[0] if ver else 0


def resolve_main_repo(workdir: Path) -> Path:
    """Return the main repository root (resolves linked git worktrees back to their main repo)."""
    try:
        proc = subprocess.run(
            ["git", "rev-parse", "--git-common-dir"],
            cwd=str(workdir),
            text=True,
            capture_output=True,
            timeout=10,
            check=False,
        )
        if proc.returncode == 0 and proc.stdout.strip():
            common = Path(proc.stdout.strip())
            if not common.is_absolute():
                common = (workdir / common).resolve()
            if common.name == ".git":
                return common.parent
    except (OSError, subprocess.TimeoutExpired):
        pass
    return workdir.resolve()


def build_gate_env(workdir: Path, base_env: dict[str, str] | None = None) -> dict[str, str]:
    """Ensure cargo and Node >=20 are on PATH in headless shells and reuse Cargo target cache."""
    env_src = os.environ if base_env is None else base_env
    env = dict(env_src)
    parts = [p for p in env.get("PATH", "").split(os.pathsep) if p]
    home = Path(env.get("HOME", "") or str(Path.home()))

    def prepend(d: Path) -> None:
        s = str(d)
        if d.is_dir() and s not in parts:
            parts.insert(0, s)

    if not shutil.which("cargo", path=os.pathsep.join(parts)):
        prepend(home / ".cargo" / "bin")

    cur_node = shutil.which("node", path=os.pathsep.join(parts))
    if not cur_node or _node_major(cur_node) < 20:
        nvm_root = home / ".nvm" / "versions" / "node"
        if nvm_root.is_dir():
            cands = [
                (ver, entry / "bin")
                for entry in nvm_root.iterdir()
                if (ver := _semver(entry.name)) and ver[0] >= 20 and (entry / "bin" / "node").is_file()
            ]
            if cands:
                cands.sort(key=lambda item: item[0], reverse=True)
                prepend(cands[0][1])

    env["PATH"] = os.pathsep.join(parts)
    if not env.get("CARGO_TARGET_DIR"):
        main_repo = resolve_main_repo(workdir)
        env["CARGO_TARGET_DIR"] = str((main_repo / "hub" / "target").resolve())
    return env


def changed_ui_paths(workdir: Path) -> bool:
    """Detect uncommitted or HEAD-commit UI changes to auto-trigger Playwright E2E."""
    paths: set[str] = set()
    for args in (
        ["git", "diff", "--name-only"],
        ["git", "diff", "--cached", "--name-only"],
        ["git", "ls-files", "--others", "--exclude-standard"],
    ):
        proc = subprocess.run(args, cwd=str(workdir), text=True, capture_output=True, check=False)
        if proc.returncode == 0:
            paths.update(p.strip() for p in proc.stdout.splitlines() if p.strip())
    if not paths:
        proc = subprocess.run(
            ["git", "diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"],
            cwd=str(workdir),
            text=True,
            capture_output=True,
            check=False,
        )
        if proc.returncode == 0:
            paths.update(p.strip() for p in proc.stdout.splitlines() if p.strip())
    return any(p.replace("\\", "/").startswith(UI_PATH_PREFIXES) for p in paths)


def first_error_line(stdout: str, stderr: str) -> str:
    for stream in (stderr, stdout):
        for raw in stream.splitlines():
            line = raw.strip()
            if line and not line.startswith(("Compiling ", "Checking ", "Finished ", "Running ", "warning: ")):
                return line[:220]
    for stream in (stderr, stdout):
        for raw in stream.splitlines():
            if raw.strip():
                return raw.strip()[:220]
    return "command failed without output"


def playwright_chromium_available(workdir: Path, env: dict[str, str] | None = None) -> bool:
    """Return True when Playwright and its Chromium binary are installed on this host."""
    main_repo = resolve_main_repo(workdir)
    nm = main_repo / "node_modules" / "playwright"
    if not nm.is_dir():
        return False
    check_env = build_gate_env(workdir) if env is None else env
    node_exe = shutil.which("node", path=check_env.get("PATH", ""))
    if not node_exe:
        return False
    probe = (
        "import fs from 'node:fs';"
        "import { chromium } from 'playwright';"
        "const p = chromium.executablePath();"
        "process.exit(p && fs.existsSync(p) ? 0 : 1);"
    )
    proc = subprocess.run(
        [node_exe, "--input-type=module", "-e", probe],
        cwd=str(main_repo),
        env=check_env,
        text=True,
        capture_output=True,
        timeout=15,
        check=False,
    )
    return proc.returncode == 0


def select_gates(
    workdir: Path,
    *,
    include_e2e: bool = False,
    auto_e2e_on_ui: bool = False,
    skip: set[str] | None = None,
    only: set[str] | None = None,
    skipped_out: list[dict[str, Any]] | None = None,
    quiet: bool = False,
) -> list[Gate]:
    gates = list(DEFAULT_GATES)
    if include_e2e:
        gates.append(E2E_GATE)
    elif auto_e2e_on_ui and changed_ui_paths(workdir):
        if playwright_chromium_available(workdir):
            gates.append(E2E_GATE)
        else:
            msg = "Playwright Chromium 未安装；如需启用 UI E2E 请在主仓库执行 npx playwright install chromium"
            if skipped_out is not None:
                skipped_out.append({"name": E2E_GATE.name, "ok": True, "status": "skip", "rc": 0, "secs": 0.0, "error": msg})
            if not quiet:
                print(f"[web_e2e] SKIP ({msg})", file=sys.stderr, flush=True)
    if only:
        gates = [g for g in gates if g.name in only]
    if skip:
        gates = [g for g in gates if g.name not in skip]
    return gates


def run_verify(
    workdir: Path,
    gates: list[Gate],
    *,
    env: dict[str, str] | None = None,
) -> tuple[bool, list[dict[str, Any]]]:
    gate_env = build_gate_env(workdir) if env is None else env
    main_repo = resolve_main_repo(workdir)
    linked_nm = False
    if any(g.name == E2E_GATE.name for g in gates):
        src_nm = main_repo / "node_modules"
        dst_nm = workdir / "node_modules"
        if src_nm.is_dir() and not dst_nm.exists():
            try:
                dst_nm.symlink_to(src_nm)
                linked_nm = True
            except OSError:
                pass

    results: list[dict[str, Any]] = []
    all_ok = True
    try:
        for gate in gates:
            t0 = time.monotonic()
            try:
                proc = subprocess.run(
                    list(gate.argv),
                    cwd=str(workdir),
                    env=gate_env,
                    text=True,
                    capture_output=True,
                    timeout=gate.timeout,
                    check=False,
                )
                dur = round(time.monotonic() - t0, 2)
                ok = proc.returncode == 0
                entry = {
                    "name": gate.name,
                    "ok": ok,
                    "status": "pass" if ok else "fail",
                    "rc": proc.returncode,
                    "secs": dur,
                    "error": "" if ok else first_error_line(proc.stdout, proc.stderr),
                }
            except subprocess.TimeoutExpired:
                entry = {
                    "name": gate.name,
                    "ok": False,
                    "status": "fail",
                    "rc": 124,
                    "secs": round(time.monotonic() - t0, 2),
                    "error": f"timed out after {gate.timeout}s",
                }
            except OSError as exc:
                entry = {
                    "name": gate.name,
                    "ok": False,
                    "status": "fail",
                    "rc": 127,
                    "secs": round(time.monotonic() - t0, 2),
                    "error": str(exc),
                }
            results.append(entry)
            if not entry["ok"]:
                all_ok = False
                break
    finally:
        if linked_nm:
            try:
                (workdir / "node_modules").unlink()
            except OSError:
                pass
    return all_ok, results


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="Run deterministic Agenct verification gates")
    p.add_argument("--workdir", default=".", help="Repository or worktree directory")
    p.add_argument("--e2e", action="store_true", help="Include Playwright E2E suite")
    p.add_argument("--auto-e2e-on-ui", action="store_true", help="Auto-include E2E when UI files changed")
    p.add_argument("--skip", default="", help="Comma-separated gate names to skip")
    p.add_argument("--only", default="", help="Comma-separated gate names to run")
    p.add_argument("--json", action="store_true", dest="as_json")
    args = p.parse_args(argv)

    workdir = Path(args.workdir).resolve()
    skip = {s.strip() for s in args.skip.split(",") if s.strip()}
    only = {s.strip() for s in args.only.split(",") if s.strip()}
    skipped: list[dict[str, Any]] = []
    gates = select_gates(
        workdir,
        include_e2e=args.e2e,
        auto_e2e_on_ui=args.auto_e2e_on_ui,
        skip=skip,
        only=only,
        skipped_out=skipped,
        quiet=args.as_json,
    )
    ok, results = run_verify(workdir, gates)
    all_results = [*results, *skipped] if ok else results
    summary = " / ".join(
        f"{r['name']} {('skip' if r.get('status') == 'skip' else ('ok' if r['ok'] else 'FAIL'))} {r['secs']:.1f}s"
        for r in all_results
    )

    if args.as_json:
        print(json.dumps({"ok": ok, "summary": summary, "gates": all_results}, ensure_ascii=False, indent=2))
    else:
        for r in results:
            mark = "OK" if r["ok"] else f"FAIL ({r['error']})"
            print(f"[{r['name']}] {mark} ({r['secs']:.1f}s)", file=sys.stdout if r["ok"] else sys.stderr)
        print(f"VERIFY {'PASS' if ok else 'FAIL'}: {summary}", file=sys.stdout if ok else sys.stderr)
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
